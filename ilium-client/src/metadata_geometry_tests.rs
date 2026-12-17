//! Geometry regressions for visible terminal metadata and child resizing.
use super::*;
use ilium_core::{PaneProgress, ProgressTaskReport, ProgressTaskStatus};
use ilium_ipc::ServerEvent;

fn terminal_app() -> (App, NodeId) {
    let mut app = App::new("geometry-regression".into(), std::env::temp_dir());
    let group = app.tree.add_group(ROOT_ID, "test").unwrap();
    let pane_id = app
        .tree
        .add_pane(group, "terminal", PaneContentKind::Terminal)
        .unwrap();
    app.panes.insert(
        pane_id,
        PaneRuntime::Terminal(Box::new(TerminalView::new(24, 80))),
    );
    app.right_panel_target = RightPanelTarget::Pane { pane_id };
    app.progress_display_now_unix_millis = 1000;
    app.set_screen_area(Rect::new(0, 0, 120, 40));
    app.take_outbound_requests();
    (app, pane_id)
}

fn show_prompt(app: &mut App, pane_id: NodeId) {
    let before = app.pane_viewport(pane_id).unwrap().content_area;
    app.tree
        .set_pane_status(
            pane_id,
            ilium_core::PaneStatus::from_activity(
                ilium_core::AgentClass::Codex,
                ilium_core::AgentActivity::Working,
                None,
            ),
        )
        .unwrap();
    crate::render_cache::apply(
        app,
        ServerEvent::PaneLastPromptChanged {
            pane_id,
            last_prompt: Some("a prompt".into()),
        },
    );
    let after = app.pane_viewport(pane_id).unwrap().content_area;
    let resized = app.take_outbound_requests().iter().any(|request| matches!(
        request, ClientRequest::ResizePane { pane_id: id, rows, .. } if *id == pane_id && *rows == after.height
    ));
    assert_eq!(resized, before.height != after.height);
}

fn show_progress(app: &mut App, pane_id: NodeId) {
    let before = app.pane_viewport(pane_id).unwrap().content_area;
    let progress = PaneProgress::new(
        1,
        ProgressTaskReport {
            job_id: "geometry".into(),
            status: ProgressTaskStatus::Running,
            percent: 50.0,
            message: "working".into(),
            details: String::new(),
            error: None,
            eta_seconds: None,
            indeterminate: false,
        },
        1000,
    )
    .unwrap();
    crate::render_cache::apply(
        app,
        ServerEvent::PaneProgressChanged {
            pane_id,
            progress_monitors: vec![progress],
        },
    );
    let after = app.pane_viewport(pane_id).unwrap().content_area;
    let resized = app.take_outbound_requests().iter().any(|request| matches!(
        request, ClientRequest::ResizePane { pane_id: id, rows, .. } if *id == pane_id && *rows == after.height
    ));
    assert_eq!(resized, before.height != after.height);
}

#[test]
fn empty_metadata_has_no_interactive_areas() {
    let (app, pane_id) = terminal_app();
    let viewport = app.pane_viewport(pane_id).unwrap();
    assert!(viewport.last_prompt_area.is_none());
    assert!(viewport.progress_area.is_none());
}

#[test]
fn whitespace_only_prompt_has_no_interactive_area() {
    let (mut app, pane_id) = terminal_app();
    app.tree
        .set_pane_status(
            pane_id,
            ilium_core::PaneStatus::from_activity(
                ilium_core::AgentClass::Codex,
                ilium_core::AgentActivity::Working,
                None,
            ),
        )
        .unwrap();
    app.tree
        .set_last_prompt(pane_id, Some(" \n\t ".into()))
        .unwrap();
    assert!(app
        .pane_viewport(pane_id)
        .unwrap()
        .last_prompt_area
        .is_none());
}

#[test]
fn disabling_metadata_reclaims_reserved_rows() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    show_progress(&mut app, pane_id);
    let reserved = app.pane_viewport(pane_id).unwrap().content_area.height;
    app.ui_settings.last_prompt_enabled = false;
    app.ui_settings.progress_monitor_enabled = false;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let reclaimed = app.pane_viewport(pane_id).unwrap().content_area.height;
    assert!(reclaimed > reserved);
    assert!(app.take_outbound_requests().iter().any(|request| matches!(request,
        ClientRequest::ResizePane { pane_id: id, rows, .. } if *id == pane_id && *rows == reclaimed
    )));
}

#[test]
fn resource_wait_resizes_once_then_holds_its_space() {
    let (mut app, pane_id) = terminal_app();
    let baseline = app.pane_viewport(pane_id).unwrap().content_area;
    for (reservation_id, wait_revision) in [
        (
            Some(ilium_core::resource_queue::ReservationId::from("wait")),
            1,
        ),
        (None, 2),
    ] {
        crate::render_cache::apply(
            &mut app,
            ServerEvent::ResourceWaitChanged {
                pane_id,
                reservation_id,
                wait_revision,
            },
        );
        let viewport = app.pane_viewport(pane_id).unwrap();
        assert!(viewport.content_area.height < baseline.height);
        assert_eq!(viewport.progress_area.is_some(), wait_revision == 1);
        assert_eq!(
            app.take_outbound_requests()
                .iter()
                .any(|request| matches!(request, ClientRequest::ResizePane { .. })),
            wait_revision == 1
        );
    }
}

#[test]
fn native_wait_shares_existing_footer_without_resizing_and_retains_saturated_monitor_hit_routes() {
    for detail_lines in [1, 4] {
        let (mut app, pane_id) = terminal_app();
        app.ui_settings.progress_max_lines = detail_lines;
        let monitors = (1..=8)
            .map(|monitor_id| {
                PaneProgress::new(
                    monitor_id,
                    ProgressTaskReport {
                        job_id: format!("ordinary-{monitor_id}"),
                        status: ProgressTaskStatus::Running,
                        percent: 50.0,
                        message: "Synthetic saturated monitor".into(),
                        details: String::new(),
                        error: None,
                        eta_seconds: None,
                        indeterminate: false,
                    },
                    1000,
                )
                .unwrap()
            })
            .collect();
        crate::render_cache::apply(
            &mut app,
            ServerEvent::PaneProgressChanged {
                pane_id,
                progress_monitors: monitors,
            },
        );
        app.take_outbound_requests();
        let before = app.pane_viewport(pane_id).unwrap();
        crate::render_cache::apply(
            &mut app,
            ServerEvent::ResourceWaitChanged {
                pane_id,
                reservation_id: Some(ilium_core::resource_queue::ReservationId::from(
                    "synthetic-wait",
                )),
                wait_revision: 1,
            },
        );
        assert_eq!(before, app.pane_viewport(pane_id).unwrap());
        assert!(!app
            .take_outbound_requests()
            .iter()
            .any(|request| matches!(request, ClientRequest::ResizePane { .. })));
        let area = before.progress_area.unwrap();
        let native_rows = app.resource_wait_footer_rows(pane_id, area.height);
        assert_eq!(native_rows, if detail_lines == 1 { 1 } else { 2 });
        let ordinary = Rect::new(
            area.x,
            area.y + native_rows,
            area.width,
            area.height - native_rows,
        );
        assert!(ordinary.height >= 1);
        assert!(app
            .progress_monitor_at(
                pane_id,
                area,
                ratatui::layout::Position::new(area.x, area.y)
            )
            .is_none());
        assert_eq!(
            app.progress_monitor_at(
                pane_id,
                area,
                ratatui::layout::Position::new(ordinary.x, ordinary.y)
            )
            .unwrap()
            .monitor_id,
            1
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                app.resource_wait_footer(
                    frame,
                    Rect::new(area.x, area.y, area.width, native_rows),
                    pane_id,
                );
                crate::progress_bar::render_monitors(
                    frame,
                    ordinary,
                    &app.visible_progress_monitors(pane_id),
                    detail_lines.into(),
                    app.ui_settings.color_scheme,
                    1000,
                );
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Resource wait"));
        assert!(rendered.contains(if detail_lines == 1 {
            "+7 more"
        } else {
            "+6 more"
        }));
        crate::render_cache::apply(
            &mut app,
            ServerEvent::ResourceWaitChanged {
                pane_id,
                reservation_id: None,
                wait_revision: 2,
            },
        );
        assert_eq!(before, app.pane_viewport(pane_id).unwrap());
    }
}

#[test]
fn new_metadata_resizes_then_holds_geometry_until_expiry() {
    let (mut app, pane_id) = terminal_app();
    let baseline = app.pane_viewport(pane_id).unwrap().content_area;
    show_prompt(&mut app, pane_id);
    let with_prompt = app.pane_viewport(pane_id).unwrap().content_area;
    assert!(with_prompt.height < baseline.height);
    show_progress(&mut app, pane_id);
    let baseline = app.pane_viewport(pane_id).unwrap().content_area;
    assert!(baseline.height <= with_prompt.height);
    crate::render_cache::apply(
        &mut app,
        ServerEvent::PaneProgressChanged {
            pane_id,
            progress_monitors: Vec::new(),
        },
    );
    crate::render_cache::apply(
        &mut app,
        ServerEvent::PaneLastPromptChanged {
            pane_id,
            last_prompt: None,
        },
    );
    assert_eq!(app.pane_viewport(pane_id).unwrap().content_area, baseline);
    assert!(!app
        .take_outbound_requests()
        .iter()
        .any(|request| matches!(request, ClientRequest::ResizePane { .. })));
}

#[test]
fn detection_and_exit_do_not_change_the_preallocated_terminal_rectangle() {
    let (mut app, pane_id) = terminal_app();
    let before = app.pane_viewport(pane_id).unwrap();
    for status in [
        ilium_core::PaneStatus::from_activity(
            ilium_core::AgentClass::Codex,
            ilium_core::AgentActivity::Working,
            None,
        ),
        ilium_core::PaneStatus::PlainShell,
    ] {
        crate::render_cache::apply(&mut app, ServerEvent::PaneStatusChanged { pane_id, status });
        assert_eq!(
            app.pane_viewport(pane_id).unwrap().content_area,
            before.content_area
        );
        assert!(!app
            .take_outbound_requests()
            .iter()
            .any(|r| matches!(r, ClientRequest::ResizePane { .. })));
    }
}

#[test]
fn hiding_a_completed_footer_preserves_geometry_and_result() {
    let (mut app, pane_id) = terminal_app();
    let progress = PaneProgress::new(
        2,
        ProgressTaskReport {
            job_id: "expiry".into(),
            status: ProgressTaskStatus::Done,
            percent: 100.0,
            message: "finished marker".into(),
            details: String::new(),
            error: None,
            eta_seconds: None,
            indeterminate: false,
        },
        1000,
    )
    .unwrap();
    crate::render_cache::apply(
        &mut app,
        ServerEvent::PaneProgressChanged {
            pane_id,
            progress_monitors: vec![progress],
        },
    );
    app.take_outbound_requests();
    let before = app.pane_viewport(pane_id).unwrap();
    assert!(app.shows_progress_footer(pane_id));
    assert!(app.tick_completed_progress_display(61_000));
    assert!(!app.shows_progress_footer(pane_id));
    assert_eq!(
        app.pane_viewport(pane_id).unwrap().content_area,
        before.content_area
    );
    assert!(!app.tree.pane_progress(pane_id).is_empty());
    assert!(!app
        .take_outbound_requests()
        .iter()
        .any(|request| matches!(request, ClientRequest::ResizePane { .. })));
}

#[test]
fn an_explicit_slot_setting_change_still_resizes_the_child() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    let before = app.pane_viewport(pane_id).unwrap().content_area.height;
    app.ui_settings.last_prompt_enabled = false;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let after = app.pane_viewport(pane_id).unwrap();
    assert_eq!(
        after.content_area.height,
        // The banner's bottom rule row is released together with the banner.
        before
            + u16::from(app.ui_settings.last_prompt_max_lines)
            + u16::from(crate::theme::section_frames_enabled())
    );
    assert!(app.take_outbound_requests().iter().any(|r| matches!(r,
        ClientRequest::ResizePane { pane_id: id, rows, .. } if *id == pane_id && *rows == after.content_area.height
    )));
}

#[test]
fn rejected_resize_preserves_geometry_and_can_be_retried_after_admission_returns() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    // A shared general test client lets unrelated parallel tests consume the
    // credits needed by this retry assertion. Give this fixture its own tenant.
    app.outbound_admission = Some(crate::execution::test_document_client());
    let before = app.requested_pane_sizes[&pane_id];
    let admission = app.outbound_admission.take();
    assert!(
        admission.is_some(),
        "fixture must start with outbound credits"
    );
    app.ui_settings.last_prompt_enabled = false;
    let viewport = app.pane_viewport(pane_id).unwrap();
    let desired = (
        viewport.content_area.height.max(1),
        viewport.content_area.width.max(1),
    );
    assert_ne!(desired, before);

    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    assert!(app.take_outbound_requests().is_empty());
    assert_eq!(
        app.requested_pane_sizes[&pane_id], before,
        "a rejected resize must not be credited as queued"
    );
    let Some(PaneRuntime::Terminal(view)) = app.panes.get(&pane_id) else {
        panic!("terminal fixture disappeared");
    };
    assert_eq!(
        view.desired_size, before,
        "local geometry must not advance without outbound resize admission"
    );

    app.outbound_admission = admission;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let requests = app.take_outbound_requests();
    assert_eq!(requests.len(), 1, "retry must publish exactly one resize");
    assert!(matches!(
        requests[0],
        ClientRequest::ResizePane { pane_id: id, rows, cols, .. }
            if id == pane_id && (rows, cols) == desired
    ));
    assert_eq!(app.requested_pane_sizes[&pane_id], desired);
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    assert!(app.take_outbound_requests().is_empty());
}

#[test]
fn exhausted_outbound_credits_preserve_resize_geometry_until_release() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    // Exhaust only this test's tenant, leaving parallel tests independent.
    app.outbound_admission = Some(crate::execution::test_document_client());
    let before = app.requested_pane_sizes[&pane_id];
    let client = app.outbound_admission.as_ref().unwrap().clone();
    let mut held = Vec::new();
    let mut refused = false;
    for _ in 0..256 {
        match client.try_reserve_external(ilium_execution::JobCost {
            input_bytes: 4096,
            result_bytes: 4096,
        }) {
            Ok(reservation) => held.push(reservation),
            Err(_) => {
                refused = true;
                break;
            }
        }
    }
    assert!(refused, "fixture must exhaust its finite outbound credits");
    app.ui_settings.last_prompt_enabled = false;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    assert!(app.take_outbound_requests().is_empty());
    assert_eq!(app.requested_pane_sizes[&pane_id], before);
    let Some(PaneRuntime::Terminal(view)) = app.panes.get(&pane_id) else {
        panic!("terminal fixture disappeared");
    };
    assert_eq!(view.desired_size, before);

    drop(held);
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let requests = app.take_outbound_requests();
    assert_eq!(requests.len(), 1);
    assert!(matches!(requests[0], ClientRequest::ResizePane { pane_id: id, .. } if id == pane_id));
}

#[test]
fn local_geometry_rejection_does_not_reserve_outbound_credit() {
    let (mut app, pane_id) = terminal_app();
    let before = app.requested_pane_sizes[&pane_id];
    // Keep this accounting assertion isolated from other App tests using the
    // shared default test tenant concurrently.
    app.outbound_admission = Some(crate::execution::test_document_client());
    let client = app.outbound_admission.as_ref().unwrap().clone();
    let usage = client.usage();
    app.set_screen_area(Rect::new(0, 0, 4096, 4096));
    assert!(app.take_outbound_requests().is_empty());
    assert_eq!(app.requested_pane_sizes[&pane_id], before);
    let Some(PaneRuntime::Terminal(view)) = app.panes.get(&pane_id) else {
        panic!("terminal fixture disappeared");
    };
    assert_eq!(view.desired_size, before);
    assert_eq!(client.usage().jobs, usage.jobs);
    assert_eq!(client.usage().input_bytes, usage.input_bytes);
    assert_eq!(client.usage().result_bytes, usage.result_bytes);
}

#[test]
fn a_server_confirmed_feature_setting_changes_geometry_once() {
    let (mut app, pane_id) = terminal_app();
    show_progress(&mut app, pane_id);
    let before = app.pane_viewport(pane_id).unwrap().content_area.height;
    crate::render_cache::apply(
        &mut app,
        ServerEvent::ProgressMonitorEnabledChanged { enabled: false },
    );
    let after = app.pane_viewport(pane_id).unwrap();
    assert_eq!(
        after.content_area.height,
        // The footer's rule row is released with the footer.
        before
            + 1
            + u16::from(app.ui_settings.progress_max_lines)
            + u16::from(crate::theme::section_frames_enabled())
    );
    assert!(app.take_outbound_requests().iter().any(
        |request| matches!(request, ClientRequest::ResizePane { pane_id: id, .. } if *id == pane_id)
    ));
    crate::render_cache::apply(
        &mut app,
        ServerEvent::ProgressMonitorEnabledChanged { enabled: false },
    );
    assert!(app.take_outbound_requests().is_empty());
}

#[test]
fn metadata_reservation_preserves_one_terminal_row_in_a_small_split() {
    let viewports = crate::split_layout::allocate_viewports(
        Rect::new(0, 0, 80, 12),
        ilium_core::SplitOrientation::Vertical,
        &[NodeId(1), NodeId(2)],
    );
    for viewport in viewports {
        assert!(viewport.content_area.height > 0);
        let with_slots = viewport
            .with_agent_toolbar_reserved(false)
            .with_last_prompt_reserved(4, 0, false)
            .with_progress_reserved(5, false);
        assert!(with_slots.content_area.height >= 1);
        assert!(with_slots
            .outer_area
            .contains(ratatui::layout::Position::new(
                with_slots.content_area.x,
                with_slots.content_area.y
            )));
    }
}

#[test]
fn small_terminal_keeps_both_metadata_displays_and_a_terminal_row() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    show_progress(&mut app, pane_id);
    app.set_screen_area(Rect::new(0, 0, 120, 9));
    let viewport = app.pane_viewport(pane_id).unwrap();
    assert!(viewport.last_prompt_area.is_some());
    assert!(viewport.progress_area.is_some());
    assert_eq!(viewport.content_area.height, 1);
}

#[test]
fn genuine_outer_terminal_resize_updates_the_child_geometry() {
    let (mut app, pane_id) = terminal_app();
    let before = app.pane_viewport(pane_id).unwrap().content_area.height;
    app.set_screen_area(Rect::new(0, 0, 120, 50));
    let after = app.pane_viewport(pane_id).unwrap();
    assert_eq!(after.content_area.height, before + 10);
    assert!(app.take_outbound_requests().iter().any(|r| matches!(r,
        ClientRequest::ResizePane { pane_id: id, rows, .. } if *id == pane_id && *rows == after.content_area.height
    )));
}

#[test]
fn editors_and_boards_do_not_inherit_terminal_metadata_slots() {
    for kind in [PaneContentKind::Editor, PaneContentKind::Board] {
        let mut app = App::new("nonterminal-geometry".into(), std::env::temp_dir());
        let group = app.tree.add_group(ROOT_ID, "test").unwrap();
        let pane_id = app.tree.add_pane(group, "nonterminal", kind).unwrap();
        app.right_panel_target = RightPanelTarget::Pane { pane_id };
        app.set_screen_area(Rect::new(0, 0, 120, 40));
        let viewport = app.pane_viewport(pane_id).unwrap();
        assert!(viewport.toolbar_area.is_none());
        assert!(viewport.last_prompt_area.is_none());
        assert!(viewport.progress_area.is_none());
    }
}

// Synthetic wire fixture: resize refusals must identify the requested geometry
// instead of invalidating unrelated panes through a generic status message.
fn refused_resize_event(pane_id: NodeId, size: (u16, u16)) -> ServerEvent {
    serde_json::from_value(serde_json::json!({
        "PaneResizeRejected": {
            "pane_id": pane_id,
            "rows": size.0,
            "cols": size.1,
            "message": "forced resize refusal"
        }
    }))
    .expect("the protocol must preserve pane-specific resize refusals")
}

#[test]
fn a_server_refused_resize_can_be_explicitly_retried_without_replaying_input() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    app.ui_settings.last_prompt_enabled = false;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let requested = app.requested_pane_sizes[&pane_id];
    let first = app.take_outbound_requests();
    assert!(first.iter().any(|request| matches!(request,
        ClientRequest::ResizePane { pane_id: id, rows, cols, .. }
            if *id == pane_id && (*rows, *cols) == requested
    )));

    crate::render_cache::apply(&mut app, refused_resize_event(pane_id, requested));
    assert!(!app.requested_pane_sizes.contains_key(&pane_id));
    assert!(app
        .status_message
        .as_deref()
        .unwrap()
        .contains("forced resize refusal"));
    assert!(
        app.take_outbound_requests().is_empty(),
        "refusal must not replay input or resize automatically"
    );

    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let retried = app.take_outbound_requests();
    assert_eq!(retried.len(), 1);
    assert!(matches!(retried[0],
        ClientRequest::ResizePane { pane_id: id, rows, cols, .. }
            if id == pane_id && (rows, cols) == requested
    ));
}

#[test]
fn an_old_resize_refusal_does_not_invalidate_a_newer_requested_geometry() {
    let (mut app, pane_id) = terminal_app();
    show_prompt(&mut app, pane_id);
    let old = app.requested_pane_sizes[&pane_id];
    app.ui_settings.last_prompt_enabled = false;
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    let newer = app.requested_pane_sizes[&pane_id];
    assert_ne!(old, newer);
    app.take_outbound_requests();

    crate::render_cache::apply(&mut app, refused_resize_event(pane_id, old));
    assert_eq!(app.requested_pane_sizes[&pane_id], newer);
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    assert!(app.take_outbound_requests().is_empty());
}

#[test]
fn an_unrelated_server_error_does_not_cause_terminal_resize_churn() {
    let (mut app, pane_id) = terminal_app();
    let requested = app.requested_pane_sizes[&pane_id];
    crate::render_cache::apply(
        &mut app,
        ServerEvent::Error {
            message: "synthetic unrelated request failure".into(),
        },
    );
    assert_eq!(app.requested_pane_sizes[&pane_id], requested);
    app.resize_displayed_panes(PaneResizeCause::UserInterfaceSettings);
    assert!(app.take_outbound_requests().is_empty());
}

#[test]
fn padding_insets_only_the_terminal_content_not_the_metadata_bars() {
    let (mut app, pane_id) = terminal_app();
    let plain = app.pane_viewport(pane_id).unwrap();
    app.padding_settings.mode = crate::padding::PaddingMode::Enabled;
    let padded = app.pane_viewport(pane_id).unwrap();
    // Every bar keeps its unpadded geometry, edge to edge.
    assert_eq!(padded.toolbar_area, plain.toolbar_area);
    assert_eq!(padded.last_prompt_area, plain.last_prompt_area);
    assert_eq!(padded.progress_area, plain.progress_area);
    assert_eq!(padded.toolbar_rule, plain.toolbar_rule);
    assert_eq!(padded.progress_rule, plain.progress_rule);
    // Only the terminal itself moves in by the default one cell per side.
    assert_eq!(padded.content_area.x, plain.content_area.x + 1);
    assert_eq!(padded.content_area.y, plain.content_area.y + 1);
    assert_eq!(padded.content_area.width, plain.content_area.width - 2);
    assert_eq!(padded.content_area.height, plain.content_area.height - 2);
}

#[test]
fn losing_a_goal_only_banner_preserves_terminal_geometry() {
    use crate::session_goal_store::CodexContext;
    use ilium_agent_session::goal_evidence::GoalPhase;
    use std::collections::BTreeMap;
    use std::time::Instant;

    for clear in [false, true] {
        let (mut app, pane_id) = terminal_app();
        app.ui_settings.last_prompt_enabled = true;
        app.ui_settings.goal_tab_enabled = true;
        app.tree
            .set_pane_status(
                pane_id,
                ilium_core::PaneStatus::from_activity(
                    ilium_core::AgentClass::Codex,
                    ilium_core::AgentActivity::Working,
                    None,
                ),
            )
            .unwrap();
        let resolution = || ServerEvent::PaneSessionIdResolved {
            pane_id,
            session_id: "synthetic-thread".into(),
            process_id: Some(42),
            process_identity_inode: Some(123),
            title_generation: 1,
            transcript_path: None,
        };
        crate::render_cache::apply(&mut app, resolution());
        let (_, session_id, project) = app.known_agent_history_context(pane_id).unwrap();
        let context = CodexContext {
            session_id,
            project,
            home: directories::BaseDirs::new()
                .unwrap()
                .home_dir()
                .to_path_buf(),
            transcript_path: None,
            process_id: 42,
            process_identity_inode: 123,
            identity_generation: 1,
            screen: Some(GoalPhase::Active),
        };
        app.session_goals
            .tick(BTreeMap::from([(pane_id, context)]), Instant::now());
        assert!(app.shows_last_prompt_banner(pane_id));
        app.resize_displayed_panes(PaneResizeCause::RightPanelPresentation);
        app.take_outbound_requests();
        let event = if clear {
            ServerEvent::PaneSessionIdCleared {
                pane_id,
                title_generation: 2,
            }
        } else {
            resolution()
        };
        crate::render_cache::apply(&mut app, event);
        assert!(!app.shows_last_prompt_banner(pane_id));
        assert!(!app.take_outbound_requests().iter().any(|request| matches!(
            request, ClientRequest::ResizePane { pane_id: id, .. } if *id == pane_id
        )));
    }
}

#[test]
fn metadata_removal_keeps_small_and_large_terminals_stable_during_grace() {
    for height in [9, 40] {
        let (mut app, pane_id) = terminal_app();
        app.set_screen_area(Rect::new(0, 0, 120, height));
        app.take_outbound_requests();
        let baseline = app.pane_viewport(pane_id).unwrap().content_area;
        show_prompt(&mut app, pane_id);
        let with_prompt = app.pane_viewport(pane_id).unwrap().content_area;
        assert!(with_prompt.height < baseline.height);
        show_progress(&mut app, pane_id);
        let baseline = app.pane_viewport(pane_id).unwrap().content_area;
        assert!(baseline.height <= with_prompt.height);
        crate::render_cache::apply(
            &mut app,
            ServerEvent::PaneProgressChanged {
                pane_id,
                progress_monitors: Vec::new(),
            },
        );
        crate::render_cache::apply(
            &mut app,
            ServerEvent::PaneLastPromptChanged {
                pane_id,
                last_prompt: None,
            },
        );
        assert_eq!(app.pane_viewport(pane_id).unwrap().content_area, baseline);
        assert!(!app.take_outbound_requests().iter().any(|request| matches!(
            request,
            ClientRequest::ResizePane { pane_id: id, .. } if *id == pane_id
        )));
        assert!(baseline.height >= 1);
    }
}
