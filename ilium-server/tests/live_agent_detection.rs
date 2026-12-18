//! End-to-end test of the *whole* live agent-detection pipeline: process
//! spawn -> `sysinfo` sees it -> `ilium_detect::identify_agent` matches
//! `"codex"` by real process name -> screen text scraped from a real,
//! live `vt100` parser feed (`ilium-pty`) -> `ilium_detect::classify_activity`
//! -> a `PaneStatus` change reaches a connected IPC client. This is
//! meaningfully different from `ilium-detect`'s own fixture-based unit
//! tests (which only exercise the two pure classification functions in
//! isolation, never the loop/process/IPC plumbing around them) and from
//! `smoke.rs` (which never spawns anything that looks like an agent CLI).
//!
//! Per `CLAUDE.md`: "No test should depend on a real `claude` or `codex`
//! binary being installed -- detection tests run against captured
//! fixture text, never by shelling out to the real CLI." This test
//! doesn't violate that: it never invokes a real `claude`/`codex`
//! binary. Instead, it writes a tiny fake shell script literally named
//! `codex` into a tempdir and spawns it by its *absolute* path, so
//! `ilium_detect::identify_agent`'s real, unmodified process-name
//! matching (`BuiltinAgentProvider::ALL`, checked against `sysinfo`'s real process
//! list -- the kernel names a process after the file it was exec'd from,
//! not the path used to reach it, so an absolute-path-invoked script
//! named `codex` is still reported as `codex`) genuinely finds it,
//! exactly as it would find a real Codex process, without this
//! workspace's tests ever shelling out to OpenAI's actual CLI or
//! requiring it to be installed on the machine running this suite.
//!
//! Deliberately an absolute path, not a bare `codex` added to `PATH`:
//! this test's own development turned up that a login shell's rc files
//! (`~/.zshenv`, etc. -- `TerminalOrigin::Command` runs `$SHELL -c
//! "<command_line>"`, and most interactive shells still source at least
//! one rc file even in `-c` mode) can silently re-order or rewrite
//! `PATH`, so a `PATH`-prepended fake binary can lose a race against a
//! *real* `codex` install already on the developer's machine -- exactly
//! the failure mode this whole test exists to never risk. An absolute
//! path sidesteps `PATH`/rc-file resolution entirely and is
//! unconditionally deterministic.
//!
//! The fake script produces the two observable screen-text signals the
//! detector owns: Codex's wide shared-footer goal suffix plus activity state
//! (`ilium-detect/src/lib.rs`'s `WORKING_MARKER`, the literal substring
//! `"esc to interrupt"`) for a few seconds, then clearing the screen and
//! printing something else -- simulating a turn finishing. Everything
//! downstream of that (the real `sysinfo` process-tree walk, the real
//! `vt100` screen-text scrape, the real classification, the real
//! `PaneDetectedStateChanged` broadcast) is exactly the production code path,
//! nothing faked except the one external binary name and its output.

//! Runs on every platform. The fixtures used to be `#!/bin/sh` scripts, which
//! is why this whole file was `#![cfg(unix)]` and Windows had no end-to-end
//! agent-detection coverage at all. They are now real executables built by
//! `ilium-test-fixtures` for whatever platform the suite is running on; see
//! that crate's docs for why each fixture's behaviour travels in a sidecar
//! file rather than in argv.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ilium_core::{NodeId, PaneStatus, ROOT_ID};
use ilium_ipc::{
    read_frame, write_frame, AgentDebugEventKind, ClientRequest, NewPaneKind, ServerEvent,
};
use ilium_server::config::DetectionConfig;
use ilium_server::SoundPlayer;
use ilium_test_fixtures::{install, FixtureBehavior};

mod common;
use common::{expect_event, read_initial_state, TestServer};

/// How long the fake `codex` script prints the `"esc to interrupt"`
/// marker before switching to its idle phase. Long enough to comfortably
/// span several real detection-loop wakeups (`ilium-server::detection`'s
/// `run_loop` sleeps to the nearest due pane's deadline, which
/// `interval_for` derives directly from `DetectionConfig`'s
/// `working_poll_interval`/`idle_poll_interval` -- there is no fixed
/// underlying tick the config merely samples) even under test-runner load.
const WORKING_PHASE_SECONDS: u32 = 12;

/// Generous relative to the fixed ~1s tick granularity above -- covers a
/// slow CI runner without ever being so long a genuine regression would
/// make this test slow to fail.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

struct RecordingSoundPlayer {
    calls: Arc<Mutex<Vec<Option<ilium_sound::SoundEvent>>>>,
}

impl SoundPlayer for RecordingSoundPlayer {
    fn play(
        &self,
        _settings: &ilium_sound::SoundSettings,
        event: Option<ilium_sound::SoundEvent>,
    ) -> Result<(), ilium_sound::SoundError> {
        self.calls.lock().unwrap().push(event);
        Ok(())
    }
}

/// Installs a fixture executable named exactly `codex` into `bin_dir` and
/// returns its absolute path -- never the real system `PATH`, never a real
/// Codex binary (see this file's module docs on why this is spawned by
/// absolute path rather than added to `PATH`).
///
/// It prints a line containing the literal `ilium_detect::classify_activity`
/// "working" marker (`"esc to interrupt"`) once a second for
/// [`WORKING_PHASE_SECONDS`], then clears the screen and prints something else
/// -- the screen must actually stop *containing* the marker for a real `Idle`
/// reclassification, not merely stop *adding* new instances of it, since
/// `vt100::Screen::contents()` reflects the current visible screen, not an
/// ever-growing scrollback.
fn write_fake_codex_binary(bin_dir: &std::path::Path) -> std::path::PathBuf {
    install(
        bin_dir,
        "codex",
        &FixtureBehavior::WorkingThenIdle {
            working_seconds: WORKING_PHASE_SECONDS,
        },
    )
    .path
}

/// A fake agent that reports working until the caller says otherwise, then
/// reports completion. Returns both the script and the marker file that
/// drives the transition.
///
/// Marker-driven rather than timed: a fixture that is "working" for a fixed
/// two seconds is only observed in that state if a detection poll happens to
/// land inside the window, and on a loaded CI runner the first poll after
/// pane creation routinely does not. The test would then never see the
/// working status it is about to acknowledge -- a failure about scheduling
/// luck, not about the behaviour under test.
fn write_finished_fake_codex_binary(
    bin_dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let finish_marker = bin_dir.join("finish-marker");
    let installed = install(
        bin_dir,
        "codex",
        &FixtureBehavior::WorkingUntilMarker {
            marker_path: finish_marker.clone(),
        },
    );
    (installed.path, finish_marker)
}

/// Resolves the first pane created through the root shortcut. The server
/// deliberately translates that legacy shortcut into `project -> default ->
/// pane`, so these end-to-end assertions must follow the user-visible tree
/// rather than assuming a group may live directly under the root.
fn first_launch_project_pane(tree: &ilium_core::Tree) -> NodeId {
    let project_id = tree
        .project_ids()
        .into_iter()
        .next()
        .expect("a launch project should exist for the pane");
    let default_group = tree
        .children_of(project_id)
        .expect("project is a container")
        .first()
        .copied()
        .expect("a default group should have been created for the pane");
    tree.children_of(default_group)
        .expect("default group is a container")[0]
}

/// Returns the pane's node as carried by a tree-changing event. A change
/// confined to one pane (a title, a title reset) is published as
/// `PaneNodeChanged`; a structural change is published as a full
/// `TreeSnapshot`. Assertions about the pane must accept either form.
fn pane_node_in_event(event: &ServerEvent, pane_id: NodeId) -> Option<&ilium_core::Node> {
    match event {
        ServerEvent::TreeSnapshot(tree) => tree.get(pane_id),
        ServerEvent::PaneNodeChanged(node) if node.id == pane_id => Some(node.as_ref()),
        _ => None,
    }
}

#[tokio::test]
async fn focusing_a_finished_agent_clears_its_bell_through_live_ipc() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the finished fake codex");
    let (fake_codex_path, finish_marker) = write_finished_fake_codex_binary(fake_bin_dir.path());
    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(100),
        idle_poll_interval: Duration::from_millis(100),
        auto_answer_interstitial_prompts: true,
    };
    let mut server =
        TestServer::start_with_detection_config("focus-acknowledgement-test", detection_config)
            .await;
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "focus-acknowledgement-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("attach to the live focus-acknowledgement session");
    read_initial_state(&mut client, Duration::from_secs(5)).await;

    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(fake_codex_path.to_string_lossy().to_string()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("start the live finished fake Codex agent");
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!("predicate only matches TreeSnapshot");
    };
    let pane_id = first_launch_project_pane(&tree);

    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed_id, status, .. }
                if *changed_id == pane_id
                    && matches!(status, PaneStatus::Agent(agent)
                        if agent.class == ilium_core::AgentClass::Codex
                            && agent.turn == ilium_core::AgentTurn::Working
                            && agent.goal.is_none()
                            && !agent.completion_unread)
        )
    })
    .await;

    let mut observer = server.connect().await;
    write_frame(
        &mut observer,
        &ClientRequest::Attach {
            session: "focus-acknowledgement-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("attach the observer client before completion");
    read_initial_state(&mut observer, Duration::from_secs(5)).await;

    // Only now: the fixture holds its working state until this marker exists,
    // so the working status above cannot have been missed between polls.
    std::fs::write(&finish_marker, b"finish").expect("release the fake agent into its done state");
    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed_id, status, .. }
                if *changed_id == pane_id
                    && matches!(status, PaneStatus::Agent(agent)
                        if agent.class == ilium_core::AgentClass::Codex
                            && agent.turn == ilium_core::AgentTurn::Idle
                            && agent.goal.is_none()
                            && agent.completion_unread)
        )
    })
    .await;
    let _ = expect_event(&mut observer, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed_id, status, .. }
                if *changed_id == pane_id
                    && matches!(status, PaneStatus::Agent(agent)
                        if agent.class == ilium_core::AgentClass::Codex
                            && agent.turn == ilium_core::AgentTurn::Idle
                            && agent.completion_unread)
        )
    })
    .await;

    write_frame(
        &mut client,
        &ClientRequest::SetPaneFocus {
            pane_id,
            focused: true,
        },
    )
    .await
    .expect("open the completed agent pane");
    let acknowledged_event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(
            event,
            ServerEvent::PaneStatusChanged { pane_id: changed_id, status }
                if *changed_id == pane_id
                    && *status
                        == PaneStatus::from_activity(ilium_core::AgentClass::Codex, ilium_core::AgentActivity::Idle, None)
        )
    })
    .await;
    assert!(matches!(
        acknowledged_event,
        ServerEvent::PaneStatusChanged { .. }
    ));

    let observer_acknowledged_event =
        expect_event(&mut observer, Duration::from_secs(5), |event| {
            matches!(
                event,
                ServerEvent::PaneStatusChanged { pane_id: changed_id, status }
                    if *changed_id == pane_id
                        && matches!(status, PaneStatus::Agent(agent)
                            if agent.class == ilium_core::AgentClass::Codex
                                && agent.turn == ilium_core::AgentTurn::Idle
                                && !agent.completion_unread)
            )
        })
        .await;
    assert!(matches!(
        observer_acknowledged_event,
        ServerEvent::PaneStatusChanged { .. }
    ));

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("stop the live focus-acknowledgement session");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

#[tokio::test]
async fn a_real_process_named_codex_preserves_its_pursuing_goal_status_through_the_whole_pipeline()
{
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake codex binary");
    let fake_codex_path = write_fake_codex_binary(fake_bin_dir.path());

    // Short poll intervals so a real `Working -> Idle` transition shows up
    // within this test's timeout instead of the real default's 5s/45s
    // cadence -- `run_loop` sleeps to the nearest due pane's own deadline
    // (see `WORKING_PHASE_SECONDS`'s doc comment), so this directly speeds
    // up the loop's wake cadence for this pane rather than merely making it
    // eligible for recheck sooner within some slower, fixed tick.
    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(200),
        idle_poll_interval: Duration::from_millis(200),
        auto_answer_interstitial_prompts: true,
    };
    let sound_calls = Arc::new(Mutex::new(Vec::new()));
    let mut initially_disabled_sound = ilium_sound::SoundSettings::default();
    initially_disabled_sound.events.agent_finished = false;
    let mut server = TestServer::start_with_sound_player(
        "live-agent-detection-test",
        detection_config,
        initially_disabled_sound,
        Arc::new(RecordingSoundPlayer {
            calls: Arc::clone(&sound_calls),
        }),
    )
    .await;
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-agent-detection-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("write Attach request");
    read_initial_state(&mut client, Duration::from_secs(5)).await;
    write_frame(
        &mut client,
        &ClientRequest::UpdateAgentDebugMenu { enabled: true },
    )
    .await
    .expect("enable live per-agent debug capture");
    let _ = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::AgentDebugMenuChanged { enabled: true })
    })
    .await;
    write_frame(
        &mut client,
        &ClientRequest::UpdateSoundSettings {
            settings: ilium_sound::SoundSettings::default(),
        },
    )
    .await
    .expect("enable finished sounds through the live IPC settings path");

    // `TerminalOrigin::Command` runs `$SHELL -c "<command_line>"` (see
    // `ilium-server::pane::spawn_terminal_session`); passing the fake
    // script's absolute path as the whole command line means the real
    // process that ends up running is *exactly* this fake script --
    // named, and therefore reported by `sysinfo`/`identify_agent`,
    // exactly `codex` (see this file's module docs on why an absolute
    // path is used here instead of relying on `PATH`).
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(fake_codex_path.to_string_lossy().to_string()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("write NewPane request");
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!("predicate only matches TreeSnapshot");
    };
    let pane_id = first_launch_project_pane(&tree);

    // Focus is set here, before any turn has completed, so
    // `handle_set_pane_focus`'s completion acknowledgement has nothing to
    // acknowledge yet (see `focusing_a_finished_agent_clears_its_bell_through_live_ipc`
    // for the case where focus arrives *after* completion and does clear it).
    // The later Working -> Done transition below must therefore still happen
    // on its own, and the later Done -> Idle transition must come from the
    // queued prompt's delivery gate, not from this early focus call.
    write_frame(
        &mut client,
        &ClientRequest::SetPaneFocus {
            pane_id,
            focused: true,
        },
    )
    .await
    .expect("focus the live fake agent pane");

    write_frame(
        &mut client,
        &ClientRequest::EnqueuePrompt {
            pane_id,
            text: "queued-live-marker".to_string(),
            delivery: ilium_core::PromptQueueDelivery::Once,
        },
    )
    .await
    .expect("enqueue prompt through live IPC");
    let queued_tree = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(tree) if tree.prompt_queue_len(pane_id) == Some(1))
    })
    .await;
    assert!(matches!(queued_tree, ServerEvent::TreeSnapshot(_)));

    // Structural assertion #1: the real detection loop, walking the real
    // `sysinfo` process tree, must identify the spawned process as a
    // Codex agent (by real process name, via
    // `ilium_detect::BuiltinAgentProvider::ALL`) and classify it `Working` (by
    // real `vt100` screen-text scrape, via `ilium_detect::classify_activity`
    // matching the literal `"esc to interrupt"` marker this fake script
    // prints), and preserve the `Pursuing goal (5m)` suffix at the end of its
    // shared metadata footer as
    // `AgentState` --
    // broadcast as a real `PaneDetectedStateChanged` event to this
    // real connected IPC client.
    let working_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed_id, status, .. }
                if *changed_id == pane_id
                    && matches!(
                        status,
                        PaneStatus::Agent(ilium_core::AgentState {
                            turn: ilium_core::AgentTurn::Working,
                            goal: Some(ilium_core::GoalState::Active),
                            ..
                        })
                    )
        )
    })
    .await;
    let ServerEvent::PaneDetectedStateChanged { status, .. } = &working_event else {
        unreachable!("predicate only matches PaneDetectedStateChanged");
    };
    assert!(
        matches!(
            status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: ilium_core::AgentClass::Codex,
                turn: ilium_core::AgentTurn::Working,
                goal: Some(ilium_core::GoalState::Active),
                ..
            })
        ),
        "expected the real process tree walk to identify this pane as Codex, got {status:?}"
    );
    assert!(
        sound_calls.lock().unwrap().is_empty(),
        "the first Working classification is not a completed turn and must stay silent"
    );

    // Structural assertion #2: once the script clears the screen, both the
    // working marker and goal footer become temporarily absent. The real,
    // unmodified pipeline must retain goal ownership for the same process and
    // reclassify the pane `Done`, not plain `Idle`, even though it is focused.
    // The server holds the first raw Idle sample and confirms it on the next
    // sample from the same process before emitting the durable completed-turn
    // state that drives the sound, bell, and title marker. The client must
    // never observe a bare Idle for this active-turn transition.
    let done_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed_id, status, .. }
                if *changed_id == pane_id
                    && matches!(status, PaneStatus::Agent(agent)
                        if agent.class == ilium_core::AgentClass::Codex
                            && agent.turn == ilium_core::AgentTurn::Idle
                            && agent.completion_unread
                            && agent.goal == Some(ilium_core::GoalState::Active))
        )
    })
    .await;
    let ServerEvent::PaneDetectedStateChanged { status, .. } = done_event else {
        unreachable!("predicate only matches PaneDetectedStateChanged");
    };
    assert_eq!(
        status,
        PaneStatus::from_activity(
            ilium_core::AgentClass::Codex,
            ilium_core::AgentActivity::Done,
            Some(ilium_core::GoalState::Active)
        ),
        "expected a real Working -> Done transition while preserving its goal, got {status:?}"
    );

    // Completion opens the queue gate. Its successful PTY write is fresh
    // input, so the same server-owned status immediately returns to Idle while
    // retaining the goal variant; later idle detection must not resurrect it.
    let acknowledged_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneStatusChanged { pane_id: changed_id, status }
                if *changed_id == pane_id
                    && matches!(
                        status,
                        PaneStatus::Agent(ilium_core::AgentState {
                            class: ilium_core::AgentClass::Codex,
                            turn: ilium_core::AgentTurn::Idle,
                            goal: Some(ilium_core::GoalState::Active),
                            completion_unread: false,
                        })
                    )
        )
    })
    .await;
    assert!(matches!(
        acknowledged_event,
        ServerEvent::PaneStatusChanged { .. }
    ));

    let delivered_prompt = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::ScreenUpdate { pane_id: changed_id, bytes, .. }
                if *changed_id == pane_id
                    && String::from_utf8_lossy(bytes).contains("queued:<queued-live-marker>")
        )
    })
    .await;
    assert!(matches!(delivered_prompt, ServerEvent::ScreenUpdate { .. }));

    let sound_dispatched = common::wait_until(
        || sound_calls.lock().unwrap().len() == 1,
        Duration::from_secs(5),
    )
    .await;
    assert!(
        sound_dispatched,
        "expected exactly one server-owned sound after the real Working -> Done transition"
    );
    assert_eq!(
        sound_calls.lock().unwrap().as_slice(),
        &[Some(ilium_sound::SoundEvent::AgentFinished)]
    );

    // Wait for one post-input classification to establish the stable Idle
    // baseline. The input acknowledgement changes status synchronously; the
    // next poll adds the corresponding change-only detector explanation once.
    //
    // Asked of the retained history, not of the live stream. That entry is
    // appended independently of the echoed prompt reaching the screen, and
    // either can arrive first: a host that delivers screen output later (a
    // Windows console re-renders it) puts the entry *ahead* of the echo the
    // wait above consumed, and every event skipped by that wait is gone. The
    // history keeps it wherever it landed, so polling it cannot miss it.
    let entries = {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            write_frame(
                &mut client,
                &ClientRequest::GetPaneDebugLog {
                    pane_id,
                    after_sequence: None,
                },
            )
            .await
            .expect("request the complete live debug history");
            let debug_event = expect_event(&mut client, Duration::from_secs(5), |event| {
                matches!(
                    event,
                    ServerEvent::PaneDebugLogSnapshot {
                        pane_id: changed_id,
                        ..
                    } if *changed_id == pane_id
                )
            })
            .await;
            let ServerEvent::PaneDebugLogSnapshot { entries, .. } = debug_event else {
                unreachable!("predicate only matches PaneDebugLogSnapshot");
            };
            // An Idle explanation *after* the Done one: the optional leading
            // Idle made before the agent's first output does not count.
            let done_position = entries.iter().rposition(|entry| {
                entry.kind == AgentDebugEventKind::DetectionCycle
                    && entry.context.activity == Some(ilium_core::AgentActivity::Done)
            });
            let has_post_input_idle = done_position.is_some_and(|done_position| {
                entries[done_position + 1..].iter().any(|entry| {
                    entry.kind == AgentDebugEventKind::DetectionCycle
                        && entry.context.activity == Some(ilium_core::AgentActivity::Idle)
                })
            });
            if has_post_input_idle {
                break entries;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no Idle detection explanation followed the Done one: {entries:#?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    for expected_kind in [
        AgentDebugEventKind::DetectionCycle,
        AgentDebugEventKind::PromptQueued,
        AgentDebugEventKind::PromptSubmitted,
        AgentDebugEventKind::QueuedPromptDelivered,
    ] {
        assert!(
            entries.iter().any(|entry| entry.kind == expected_kind),
            "live history should contain {expected_kind:?}: {entries:#?}"
        );
    }
    let recorded_detection_entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == AgentDebugEventKind::DetectionCycle)
        .collect();
    let mut detection_entries = recorded_detection_entries.clone();
    // One held classification can be explained twice when a slow runner's poll
    // lands between the screen clearing and the second Idle sample that
    // confirms it: first by the interrupt hint, then by the provisional-Idle
    // hold. The summary -- the classification -- is unchanged, only the rule
    // that kept it differs, so that pair is one decision. Two entries that
    // agree on the summary *and* on the rule are still counted: that is the
    // spam this assertion exists to catch.
    let activity_rule = |entry: &ilium_agent_debug::AgentDebugEntry| {
        entry
            .fields
            .iter()
            .find(|field| field.label == "Activity decision")
            .map(|field| field.value.clone())
    };
    detection_entries.dedup_by(|later, earlier| {
        later.summary == earlier.summary && activity_rule(later) != activity_rule(earlier)
    });
    // The point is that repeated polls do not spam decisions -- one entry per
    // real change, not one per tick. The Working/Done/input-acknowledged-Idle
    // progression is always recorded; whether a leading Idle precedes it is a
    // scheduling detail, because the detector can legitimately observe the pane
    // once before the agent's first bytes have been parsed. Pinning an exact
    // count asserts how fast the machine is, not how the server behaves.
    assert!(
        (3..=4).contains(&detection_entries.len()),
        "repeated polls must produce one decision per real change, optionally \
         preceded by an idle observation made before the agent's first output: \
         {detection_entries:#?}"
    );
    assert!(detection_entries.iter().all(|entry| {
        [
            "Agent identity decision",
            "Activity decision",
            "Goal decision",
            "Session identity decision",
            "Applied pane state",
        ]
        .iter()
        .all(|label| entry.fields.iter().any(|field| field.label == *label))
    }));
    assert!(detection_entries.iter().all(|entry| {
        entry.fields.iter().all(|field| {
            !field.label.contains("phase ")
                && !field.label.contains("generation")
                && !field.value.contains("NoActiveMarker")
                && !field.value.contains("AgentWithGoal")
        })
    }));
    assert!(entries.iter().any(|entry| {
        entry.kind == AgentDebugEventKind::PromptSubmitted
            && entry.fields.iter().any(|field| {
                field.label == "submitted input" && field.value == "queued-live-marker"
            })
    }));

    tokio::time::sleep(Duration::from_millis(700)).await;
    write_frame(
        &mut client,
        &ClientRequest::GetPaneDebugLog {
            pane_id,
            after_sequence: None,
        },
    )
    .await
    .expect("request history after several unchanged idle-state polls");
    let later_debug_event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(
            event,
            ServerEvent::PaneDebugLogSnapshot {
                pane_id: changed_id,
                ..
            } if *changed_id == pane_id
        )
    })
    .await;
    let ServerEvent::PaneDebugLogSnapshot {
        entries: later_entries,
        ..
    } = later_debug_event
    else {
        unreachable!("predicate only matches PaneDebugLogSnapshot");
    };
    let later_detection_entries: Vec<_> = later_entries
        .iter()
        .filter(|entry| entry.kind == AgentDebugEventKind::DetectionCycle)
        .collect();
    // Against what was recorded, not the merged decisions counted above: the
    // journal itself must be byte-for-byte unchanged by further polls.
    assert_eq!(
        later_detection_entries, recorded_detection_entries,
        "unchanged polls must not mutate timestamps, counts, fields, or sequences"
    );

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("write KillSession request");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// Installs a fixture named exactly `name` (same absolute-path-spawn
/// rationale as [`write_fake_codex_binary`]) that just idles -- the
/// argument-based session-ID-discovery tests below only care about
/// `ilium_server::session_id::discover_with_trace_staged`'s second admissible source
/// (an explicit resume argument on the command line), not activity
/// classification, so unlike [`write_fake_codex_binary`] neither ever needs
/// to print the "esc to interrupt" working marker.
fn write_idle_fake_agent_binary(bin_dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    install(bin_dir, name, &FixtureBehavior::Idle).path
}

/// A resumed-agent fixture whose exact process both exposes a resume ID in
/// argv and keeps that same transcript open. This recreates the real
/// transition window where `/resume` has invalidated argv but the open
/// descriptor has not been replaced yet.
///
/// The transcript is argv's third argument because the caller spawns it as
/// `<fixture> --resume <session-id> <transcript-path>`: the resume grammar the
/// discovery phase parses has to be genuinely present, so the path the fixture
/// holds open can only come after it.
fn write_resumed_transcript_holding_fake_agent_binary(
    bin_dir: &std::path::Path,
    name: &str,
) -> std::path::PathBuf {
    install(
        bin_dir,
        name,
        &FixtureBehavior::HoldArgument { argument_index: 3 },
    )
    .path
}

/// A fake agent that keeps one caller-supplied transcript open while it idles.
/// The process holding it is the exact PID agent detection finds, which is
/// what `session_id`'s open-descriptor phase requires.
fn write_transcript_holding_fake_agent_binary(
    bin_dir: &std::path::Path,
    name: &str,
) -> std::path::PathBuf {
    install(
        bin_dir,
        name,
        &FixtureBehavior::HoldArgument { argument_index: 1 },
    )
    .path
}

/// A fake `claude` process that renders Claude Code's real "resume full
/// session" interstitial dialog (verified live via `claude --resume` against a
/// large session, see `ilium-detect`'s
/// `claude_code_resume_full_session_prompt.txt` fixture for the exact captured
/// text) positioned in the bottom rows of a
/// `crate::pane::DEFAULT_PANE_ROWS`-tall screen, then reads exactly one byte
/// with line discipline disabled -- mirroring the real dialog's own behavior (a
/// bare digit commits with no Enter needed). Prints `AUTO_RESUME_OK` only if
/// that byte was `2`, so the test asserts on the server's actual injected
/// keystroke rather than merely on the dialog having appeared.
fn write_resume_prompt_fake_claude_binary(bin_dir: &std::path::Path) -> std::path::PathBuf {
    install(bin_dir, "claude", &FixtureBehavior::ResumePrompt).path
}

/// A Codex-shaped process reproducing 0.144.6's `/clear` descriptor lifecycle:
/// the old rollout (argv 1) stays open, `/clear` resets the conversation in
/// place, and the next submitted prompt opens a new rollout (argv 2) without
/// replacing the process.
fn write_clear_transitioning_fake_codex_binary(bin_dir: &std::path::Path) -> std::path::PathBuf {
    install(
        bin_dir,
        "codex",
        &FixtureBehavior::ClearTransition {
            first_argument_index: 1,
            second_argument_index: 2,
        },
    )
    .path
}

fn write_verified_claude_transcript(server: &TestServer, session_id: &str) -> std::path::PathBuf {
    // Slugged from the resolved path, because `TranscriptLocator` resolves
    // before it slugifies. macOS reaches a temporary directory through a
    // `/var` -> `/private/var` symlink, so an unresolved slug names a
    // directory the locator never looks in -- a different directory, not just
    // a different spelling of one.
    let resolved_cwd = ilium_platform::paths::canonicalize(&server.project_cwd)
        .unwrap_or_else(|_| server.project_cwd.clone());
    let slug: String = resolved_cwd
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let directory = server.home_dir.join(".claude").join("projects").join(slug);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{session_id}.jsonl"));
    std::fs::write(
        &path,
        serde_json::json!({
            "type": "user",
            "sessionId": session_id,
            "cwd": server.project_cwd,
            "message": {"content": "integration test prompt"}
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    path
}

fn write_verified_codex_transcript(server: &TestServer, session_id: &str) -> std::path::PathBuf {
    let directory = server.home_dir.join(".codex/sessions/2026/07/14");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("rollout-2026-07-14T12-00-00-{session_id}.jsonl"));
    std::fs::write(
        &path,
        serde_json::json!({
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": server.project_cwd}
        })
        .to_string(),
    )
    .unwrap();
    path
}

/// End-to-end test of `ilium-server::session_id`'s live wiring into the
/// detection loop: a real spawned process (named `claude`, using the same
/// absolute-path spawn mechanism as
/// [`a_real_process_named_codex_preserves_its_pursuing_goal_status_through_the_whole_pipeline`])
/// invoked with a `--resume <uuid>` argument and holding that transcript open
/// must broadcast that exact uuid as a real `ServerEvent::PaneSessionIdResolved`
/// to a real connected IPC client. It then proves `/clear` discards that ID,
/// every old title field and grouping, and the old descriptor before `/resume`
/// repeats the same invalidation contract.
#[tokio::test]
async fn a_resumed_claude_processs_session_id_is_discovered_and_broadcast() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake claude binary");
    let fake_claude_path =
        write_resumed_transcript_holding_fake_agent_binary(fake_bin_dir.path(), "claude");
    let resumed_session_id = "95fd0645-3331-408b-a7e5-36e6007bfb78";
    // Diagnostic: what the pane will actually execute. Printed to the test's
    // captured stdout, which cargo shows for a failing test.
    {
        let magic = std::fs::read(&fake_claude_path)
            .map(|bytes| bytes.iter().take(4).copied().collect::<Vec<u8>>())
            .unwrap_or_default();
        eprintln!(
            "diagnostic: fake agent {} len={:?} magic={:?}",
            fake_claude_path.display(),
            std::fs::metadata(&fake_claude_path)
                .map(|meta| meta.len())
                .ok(),
            magic
        );
        eprintln!(
            "diagnostic: SHELL={:?} PATH={:?} /bin/sh -> {:?}",
            std::env::var("SHELL").ok(),
            std::env::var("PATH").ok(),
            std::fs::read_link("/bin/sh").ok()
        );
    }

    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(200),
        idle_poll_interval: Duration::from_millis(200),
        auto_answer_interstitial_prompts: true,
    };
    let mut server =
        TestServer::start_with_detection_config("live-session-id-discovery-test", detection_config)
            .await;
    ilium_test_fixtures::set_provider_home(&fake_claude_path, &server.home_dir);
    let transcript_path = write_verified_claude_transcript(&server, resumed_session_id);
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-session-id-discovery-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("write Attach request");
    read_initial_state(&mut client, Duration::from_secs(5)).await;
    // Turns the server's own session-discovery reasoning into broadcast debug
    // entries. Without it a discovery that resolves nothing is indistinguishable
    // from one that never ran, because a decision is only recorded when the
    // identity changes.
    write_frame(
        &mut client,
        &ClientRequest::UpdateAgentDebugMenu { enabled: true },
    )
    .await
    .expect("enable the agent debug recorder");

    // Same `$SHELL -c "<command_line>"` mechanism as the `Working`/`Idle`
    // test above. The real spawned process exposes the resume ID in argv and
    // owns the verified transcript descriptor, rather than supplying either
    // signal through a fixture inside the discovery implementation.
    let command_line = format!(
        "{} --resume {resumed_session_id} {}",
        fake_claude_path.display(),
        transcript_path.display()
    );
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(command_line.clone()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("write NewPane request");
    // The pane is registered, and so visible to the detection loop, before
    // the NewPane handler broadcasts its TreeSnapshot (repository admission
    // runs in between). On a loaded host detection can therefore resolve the
    // session first, so the events read while waiting for the snapshot are
    // kept and searched instead of being discarded.
    let mut events_before_snapshot = Vec::new();
    let tree = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut client).await.expect("read a server event") {
                ServerEvent::TreeSnapshot(tree) => break tree,
                other => events_before_snapshot.push(other),
            }
        }
    })
    .await
    .expect("NewPane must broadcast a TreeSnapshot");
    let pane_id = first_launch_project_pane(&tree);
    let project_id = tree
        .project_ancestor(pane_id)
        .expect("the launched pane must belong to a project");
    assert_ne!(tree.parent_of(pane_id), Some(project_id));

    let is_resolution_of_pane = |event: &ServerEvent| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved { pane_id: changed_id, .. }
                if *changed_id == pane_id
        )
    };
    let early_resolution = events_before_snapshot
        .into_iter()
        .find(|event| is_resolution_of_pane(event));
    let resolved_event = match early_resolution {
        Some(event) => event,
        None => expect_event(&mut client, WAIT_TIMEOUT, is_resolution_of_pane).await,
    };
    let ServerEvent::PaneSessionIdResolved {
        session_id,
        process_id,
        ..
    } = resolved_event
    else {
        unreachable!("predicate only matches PaneSessionIdResolved");
    };
    assert_eq!(
        session_id, resumed_session_id,
        "expected the real process's --resume argument to be discovered verbatim"
    );
    assert!(
        process_id.is_some_and(|process_id| process_id > 0),
        "the resolved session event must carry its detected owning process"
    );

    write_frame(
        &mut client,
        &ClientRequest::SetSessionPaneTitle {
            pane_id,
            expected_session_id: resumed_session_id.to_string(),
            expected_title_generation: 0,
            expected_presentation_revision: tree.get(pane_id).unwrap().presentation_revision,
            expected_process_id: process_id,
            title: "Title From The Old Session".to_string(),
            short_title: Some("Old Session".to_string()),
            inferred_icon: Some("📜".to_string()),
            title_source: ilium_core::PaneTitleSource::Automatic,
        },
    )
    .await
    .expect("set an inferred title for the old session");
    let _ = expect_event(&mut client, Duration::from_secs(5), |event| {
        pane_node_in_event(event, pane_id)
            .is_some_and(|node| node.name == "Title From The Old Session")
    })
    .await;

    // `/clear` must be an ilium identity boundary even while this fake Claude
    // process keeps its old transcript descriptor open. A user title belongs
    // to that old conversation too, so every title field must be discarded.
    write_frame(
        &mut client,
        &ClientRequest::KeyInput {
            pane_id,
            bytes: b"/clear\r".to_vec(),
            submission: None,
        },
    )
    .await
    .expect("submit /clear to the live fake agent");
    let mut saw_session_clear = false;
    let mut saw_title_clear = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_session_clear || !saw_title_clear {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("read a Claude clear transition event");
            match event {
                ServerEvent::PaneSessionIdCleared {
                    pane_id: changed_id,
                    title_generation: 1,
                } if changed_id == pane_id => saw_session_clear = true,
                ServerEvent::PaneSessionTitleCleared {
                    pane_id: changed_id,
                    title_generation: 1,
                } if changed_id == pane_id => saw_title_clear = true,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for both Claude /clear transitions");
    let _ = expect_event(&mut client, Duration::from_secs(5), |event| {
        pane_node_in_event(event, pane_id).is_some_and(|node| {
            node.name == "<new>"
                && node.short_name.is_none()
                && node.inferred_icon.is_none()
                && node.parent == Some(project_id)
                && matches!(
                    &node.kind,
                    ilium_core::NodeKind::Pane {
                        title_source: ilium_core::PaneTitleSource::Automatic,
                        ..
                    }
                )
        })
    })
    .await;

    write_frame(
        &mut client,
        &ClientRequest::SetSessionPaneTitle {
            pane_id,
            expected_session_id: resumed_session_id.to_string(),
            expected_title_generation: 0,
            expected_presentation_revision: tree.get(pane_id).unwrap().presentation_revision,
            expected_process_id: process_id,
            title: "Stale Clear Result Must Not Return".to_string(),
            short_title: Some("Stale Clear".to_string()),
            inferred_icon: Some("📜".to_string()),
            title_source: ilium_core::PaneTitleSource::Automatic,
        },
    )
    .await
    .expect("send the pre-clear title-worker result");
    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-session-id-discovery-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("request authoritative tree after the stale clear result");
    let (tree_after_stale_clear, observed) =
        read_initial_state(&mut client, Duration::from_secs(5)).await;
    assert!(matches!(
        observed.last(),
        Some(ServerEvent::InitialStateSyncComplete)
    ));
    assert_eq!(tree_after_stale_clear.get(pane_id).unwrap().name, "<new>");
    assert_eq!(
        tree_after_stale_clear.get(pane_id).unwrap().short_name,
        None
    );

    write_frame(
        &mut client,
        &ClientRequest::KeyInput {
            pane_id,
            bytes: b"/resume\r".to_vec(),
            submission: None,
        },
    )
    .await
    .expect("submit an in-process session transition");
    let _ = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::PaneSessionIdCleared { pane_id: changed_id, .. } if *changed_id == pane_id)
    })
    .await;
    // The old transcript is deliberately still open on the exact same PID.
    // It must remain quarantined instead of immediately rebinding the ID and
    // retriggering a title request on the next fixed one-second detection tick.
    let rebound_old_session = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("read event while checking invalidated-session quarantine");
            if matches!(
                &event,
                ServerEvent::PaneSessionIdResolved {
                    pane_id: changed_id,
                    session_id,
                    ..
                } if *changed_id == pane_id && session_id.as_str() == resumed_session_id
            ) {
                return event;
            }
        }
    })
    .await;
    if let Ok(event) = rebound_old_session {
        panic!("the same PID's still-open old transcript must not restore an invalidated session ID; observed {event:?}");
    }

    // Recreate the IPC ordering race directly: a worker result tagged with
    // the cleared ID arrives after invalidation. The server's compare-and-set
    // must reject it even if the sending client had not processed the clear.
    write_frame(
        &mut client,
        &ClientRequest::SetSessionPaneTitle {
            pane_id,
            expected_session_id: resumed_session_id.to_string(),
            expected_title_generation: 0,
            expected_presentation_revision: tree.get(pane_id).unwrap().presentation_revision,
            expected_process_id: process_id,
            title: "Stale Result Must Not Return".to_string(),
            short_title: Some("Stale Result".to_string()),
            inferred_icon: Some("📜".to_string()),
            title_source: ilium_core::PaneTitleSource::Automatic,
        },
    )
    .await
    .expect("send a stale session-title result");
    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-session-id-discovery-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("request authoritative tree after stale title");
    let (authoritative_tree, observed) =
        read_initial_state(&mut client, Duration::from_secs(5)).await;
    assert!(matches!(
        observed.last(),
        Some(ServerEvent::InitialStateSyncComplete)
    ));
    assert_eq!(authoritative_tree.get(pane_id).unwrap().name, "<new>");

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("write KillSession request");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// Same proof as
/// [`a_resumed_claude_processs_session_id_is_discovered_and_broadcast`],
/// for a real process named `codex` invoked with `resume <uuid>` (Codex's
/// positional resume form, distinct from Claude's `--resume <uuid>` flag --
/// see `session_id::from_arguments`). This is the exact asymmetry this
/// feature was reported broken on ("works for Claude, not Codex"): argument
/// and exact-PID open-file evidence are symmetric between the two classes.
/// No environment/directory/newest-transcript fallback
/// exists: if neither process-bound source proves ownership, no ID is emitted.
#[tokio::test]
async fn a_resumed_codex_processs_session_id_is_discovered_and_broadcast() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake codex binary");
    let fake_codex_path = write_idle_fake_agent_binary(fake_bin_dir.path(), "codex");
    let resumed_session_id = "4e8767e0-8b01-4329-bfc6-a6087b1b1f9e";

    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(200),
        idle_poll_interval: Duration::from_millis(200),
        auto_answer_interstitial_prompts: true,
    };
    let mut server = TestServer::start_with_detection_config(
        "live-codex-session-id-discovery-test",
        detection_config,
    )
    .await;
    ilium_test_fixtures::set_provider_home(&fake_codex_path, &server.home_dir);
    write_verified_codex_transcript(&server, resumed_session_id);
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-codex-session-id-discovery-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("write Attach request");
    read_initial_state(&mut client, Duration::from_secs(5)).await;

    let command_line = format!("{} resume {resumed_session_id}", fake_codex_path.display());
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(command_line),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("write NewPane request");
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!("predicate only matches TreeSnapshot");
    };
    let pane_id = first_launch_project_pane(&tree);

    let resolved_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved { pane_id: changed_id, .. }
                if *changed_id == pane_id
        )
    })
    .await;
    let ServerEvent::PaneSessionIdResolved { session_id, .. } = resolved_event else {
        unreachable!("predicate only matches PaneSessionIdResolved");
    };
    assert_eq!(
        session_id, resumed_session_id,
        "expected the real Codex process's positional resume argument to be discovered verbatim"
    );

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("write KillSession request");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

#[tokio::test]
async fn progress_completion_notifies_a_codex_agent_without_touching_its_goal() {
    let fixture_directory = tempfile::tempdir().expect("create progress lifecycle fixtures");
    let lifecycle_log = fixture_directory.path().join("goal-lifecycle.log");
    let probe_report = fixture_directory.path().join("progress.json");
    std::fs::write(
        &probe_report,
        r#"{"job_id":"live-render","status":"running","percent":10,"message":"started"}"#,
    )
    .unwrap();
    let fake_codex = install(
        fixture_directory.path(),
        "codex",
        &FixtureBehavior::GoalLifecycle {
            log_path: lifecycle_log.clone(),
        },
    )
    .path;
    let probe = install(
        fixture_directory.path(),
        "progress-probe",
        &FixtureBehavior::PrintFile {
            path: probe_report.clone(),
        },
    )
    .path;
    let session_id = "e3046ca2-444e-4c3c-bbf0-3a875bd02cc1";
    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(100),
        idle_poll_interval: Duration::from_millis(100),
        auto_answer_interstitial_prompts: true,
    };
    let sound_calls = Arc::new(Mutex::new(Vec::new()));
    // This fixture verifies success playback, which is opt-in by default.
    let mut sound_settings = ilium_sound::SoundSettings::default();
    sound_settings.events.task_succeeded = true;
    let mut server = TestServer::start_with_sound_player_and_notifications(
        "live-progress-goal-test",
        detection_config,
        sound_settings,
        Arc::new(RecordingSoundPlayer {
            calls: Arc::clone(&sound_calls),
        }),
        ilium_server::config::NotificationsConfig {
            enabled: false,
            suppress_redundant_task_outcomes: false,
            ..ilium_server::config::NotificationsConfig::default()
        },
    )
    .await;
    ilium_test_fixtures::set_provider_home(&fake_codex, &server.home_dir);
    write_verified_codex_transcript(&server, session_id);
    let mut client = server.connect().await;
    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-progress-goal-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .unwrap();
    read_initial_state(&mut client, Duration::from_secs(5)).await;
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(format!("{} resume {session_id}", fake_codex.display())),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .unwrap();
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!();
    };
    let pane_id = first_launch_project_pane(&tree);

    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved {
                pane_id: changed_id,
                session_id: resolved,
                ..
            } if *changed_id == pane_id && resolved == session_id
        )
    })
    .await;
    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged {
                pane_id: changed_id,
                status: PaneStatus::Agent(ilium_core::AgentState {
                    class: ilium_core::AgentClass::Codex,
                    goal: Some(ilium_core::GoalState::Active),
                    turn: ilium_core::AgentTurn::Idle,
                    completion_unread: false,
                    ..
                }),
                ..
            } if *changed_id == pane_id
        )
    })
    .await;

    write_frame(
        &mut client,
        &ClientRequest::SetPaneProgressMonitor {
            request_id: 7001,
            pane_id,
            command: probe.to_string_lossy().to_string(),
            interval_seconds: 1,
        },
    )
    .await
    .unwrap();
    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::ProgressMonitorSetCompleted {
                request_id: 7001,
                result: Ok(_),
                ..
            }
        )
    })
    .await;

    let running_progress = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneProgressChanged {
                pane_id: changed_id,
                progress_monitors,
            } if *changed_id == pane_id
                && progress_monitors.len() == 1
                && progress_monitors[0].report.status == ilium_core::ProgressTaskStatus::Running
        )
    })
    .await;
    let ServerEvent::PaneProgressChanged {
        progress_monitors: running_progress,
        ..
    } = running_progress
    else {
        unreachable!();
    };
    let parked = ilium_core::project_pane_signals(
        &PaneStatus::Agent(ilium_core::AgentState {
            class: ilium_core::AgentClass::Codex,
            turn: ilium_core::AgentTurn::Idle,
            goal: Some(ilium_core::GoalState::Active),
            completion_unread: false,
        }),
        &running_progress,
        false,
        None,
    );
    assert_eq!(parked.now, ilium_core::NowSignal::Parked);
    assert!(
        sound_calls.lock().unwrap().is_empty(),
        "a Codex parked on a live task must not emit AgentFinished"
    );

    std::fs::write(
        &probe_report,
        r#"{"job_id":"live-render","status":"done","percent":100,"message":"render complete"}"#,
    )
    .unwrap();
    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneProgressChanged {
                pane_id: changed_id,
                progress_monitors,
            } if *changed_id == pane_id
                && progress_monitors
                    .iter()
                    .any(|progress| progress.report.status == ilium_core::ProgressTaskStatus::Done)
        )
    })
    .await;
    let sound_dispatched = common::wait_until(
        || sound_calls.lock().unwrap().len() == 1,
        Duration::from_secs(5),
    )
    .await;
    assert!(sound_dispatched, "the terminal task must emit one sound");
    assert_eq!(
        sound_calls.lock().unwrap().as_slice(),
        &[Some(ilium_sound::SoundEvent::TaskSucceeded)]
    );
    // The result is delivered at the next ready composer. Progress must be
    // the only thing written to the agent: no `/goal pause`, no `/goal resume`.
    let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
    let submissions = loop {
        let submissions = std::fs::read_to_string(&lifecycle_log).unwrap_or_default();
        if submissions.contains("Ilium progress monitor") {
            break submissions;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "progress result was never delivered; log: {submissions:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let submissions = std::fs::read_to_string(&lifecycle_log).unwrap_or(submissions);
    let lines = submissions.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 1, "unexpected submissions: {lines:?}");
    assert!(lines[0].contains("Ilium progress monitor"));
    assert!(lines[0].contains("live-render completed successfully"));
    assert!(!submissions.contains("/goal"));

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// Proves the first admissible source end-to-end: an agent with no session
/// ID in argv is resolved only from a project-verified transcript held open by
/// that exact detected process.
#[tokio::test]
async fn a_codex_processs_open_transcript_is_discovered_and_broadcast() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake codex binary");
    let fake_codex_path = write_transcript_holding_fake_agent_binary(fake_bin_dir.path(), "codex");
    let session_id = "6f7a8891-6c0a-4e60-9448-1e63fc74cd82";
    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(200),
        idle_poll_interval: Duration::from_millis(200),
        auto_answer_interstitial_prompts: true,
    };
    let mut server = TestServer::start_with_detection_config(
        "live-open-transcript-discovery-test",
        detection_config,
    )
    .await;
    ilium_test_fixtures::set_provider_home(&fake_codex_path, &server.home_dir);
    let transcript_path = write_verified_codex_transcript(&server, session_id);
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-open-transcript-discovery-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("write Attach request");
    read_initial_state(&mut client, Duration::from_secs(5)).await;

    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(format!(
                "{} {}",
                fake_codex_path.display(),
                transcript_path.display()
            )),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("write NewPane request");
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!("predicate only matches TreeSnapshot");
    };
    let pane_id = first_launch_project_pane(&tree);

    let resolved_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved { pane_id: changed_id, .. }
                if *changed_id == pane_id
        )
    })
    .await;
    let ServerEvent::PaneSessionIdResolved {
        session_id: resolved_session_id,
        ..
    } = resolved_event
    else {
        unreachable!("predicate only matches PaneSessionIdResolved");
    };
    assert_eq!(resolved_session_id, session_id);

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("write KillSession request");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// Reproduces the real Codex 0.144.6 failure mode end to end. `/clear` keeps
/// one process alive and its old transcript open, while the next prompt opens
/// a different rollout. The server must clear the old identity immediately,
/// quarantine it during the empty transition window, then bind the new ID from
/// the same PID even though both descriptors remain open.
#[tokio::test]
async fn codex_clear_rebinds_the_same_process_to_its_new_open_transcript() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake codex binary");
    let fake_codex_path = write_clear_transitioning_fake_codex_binary(fake_bin_dir.path());
    let old_session_id = "7a111111-1111-4111-8111-111111111111";
    let new_session_id = "7a222222-2222-4222-8222-222222222222";
    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(200),
        idle_poll_interval: Duration::from_millis(200),
        auto_answer_interstitial_prompts: true,
    };
    let mut server = TestServer::start_with_agent_debug(
        "live-codex-clear-session-transition-test",
        detection_config,
    )
    .await;
    ilium_test_fixtures::set_provider_home(&fake_codex_path, &server.home_dir);
    let old_transcript_path = write_verified_codex_transcript(&server, old_session_id);
    let new_transcript_path = write_verified_codex_transcript(&server, new_session_id);
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "live-codex-clear-session-transition-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("write Attach request");
    read_initial_state(&mut client, Duration::from_secs(5)).await;

    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(format!(
                "{} {} {}",
                fake_codex_path.display(),
                old_transcript_path.display(),
                new_transcript_path.display()
            )),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("write NewPane request");
    let event = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(event, ServerEvent::TreeSnapshot(_))
    })
    .await;
    let ServerEvent::TreeSnapshot(tree) = event else {
        unreachable!("predicate only matches TreeSnapshot");
    };
    let pane_id = first_launch_project_pane(&tree);
    let project_id = tree
        .project_ancestor(pane_id)
        .expect("the launched pane must belong to a project");
    assert_ne!(tree.parent_of(pane_id), Some(project_id));

    let initial_resolution = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved {
                pane_id: changed_id,
                session_id,
                ..
            } if *changed_id == pane_id && session_id == old_session_id
        )
    })
    .await;
    let ServerEvent::PaneSessionIdResolved {
        process_id: initial_process_id,
        title_generation: initial_title_generation,
        ..
    } = initial_resolution
    else {
        unreachable!("predicate only matches PaneSessionIdResolved");
    };
    assert!(initial_process_id.is_some());
    // Launch-time process identification can advance the title generation
    // before the first session is resolved. Fence /clear against that session.
    let clear_title_generation = initial_title_generation
        .checked_add(1)
        .expect("the submitted /clear must have a new title generation");

    write_frame(
        &mut client,
        &ClientRequest::KeyInput {
            pane_id,
            bytes: b"/clear\r".to_vec(),
            submission: None,
        },
    )
    .await
    .expect("submit /clear to the live fake Codex process");

    let mut saw_session_clear = false;
    let mut saw_title_clear = false;
    tokio::time::timeout(WAIT_TIMEOUT, async {
        while !saw_session_clear || !saw_title_clear {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("read a clear transition event");
            match event {
                ServerEvent::PaneSessionIdCleared {
                    pane_id: changed_id,
                    title_generation,
                } if changed_id == pane_id => {
                    assert_eq!(title_generation, clear_title_generation);
                    saw_session_clear = true;
                }
                ServerEvent::PaneSessionTitleCleared {
                    pane_id: changed_id,
                    title_generation,
                } if changed_id == pane_id => {
                    // A launch-time title clear can follow the initial session
                    // resolution. Only the submitted clear's exact generation
                    // satisfies this fence; stale or later events cannot.
                    saw_title_clear |= title_generation == clear_title_generation;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for both /clear state transitions");

    let reset_after_clear = expect_event(&mut client, Duration::from_secs(5), |event| {
        matches!(
            event,
            ServerEvent::TreeSnapshot(tree)
                if tree.get(pane_id).is_some_and(|node| {
                    node.name == "<new>" && node.parent == Some(project_id)
                })
        )
    })
    .await;
    assert!(matches!(reset_after_clear, ServerEvent::TreeSnapshot(_)));

    // The fake process still holds only the invalidated old transcript until
    // its next prompt, matching the real Codex transition window exactly.
    let rebound_old_session = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("read event while checking the /clear quarantine");
            if matches!(
                event,
                ServerEvent::PaneSessionIdResolved {
                    pane_id: changed_id,
                    session_id,
                    ..
                } if changed_id == pane_id && session_id == old_session_id
            ) {
                return;
            }
        }
    })
    .await;
    assert!(
        rebound_old_session.is_err(),
        "the old rollout must stay quarantined while Codex waits for its next prompt"
    );

    // A wall-clock quarantine alone does not prove the asynchronous detector
    // applied an unresolved sample. A sample crossing either input fence is
    // correctly discarded. Observe the actual journal edge before advancing
    // the fake process to the replacement transcript.
    write_frame(
        &mut client,
        &ClientRequest::GetPaneDebugLog {
            pane_id,
            after_sequence: None,
        },
    )
    .await
    .expect("read the post-clear discovery boundary");
    let window = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(event, ServerEvent::PaneDebugLogSnapshot { pane_id: id, .. } if *id == pane_id)
    }).await;
    let ServerEvent::PaneDebugLogSnapshot { entries, .. } = window else {
        unreachable!("predicate only matches the requested journal");
    };
    let clear_correlation = entries
        .iter()
        .find(|entry| {
            entry.kind == AgentDebugEventKind::SessionCleared
                && entry.summary.contains("submitted command")
        })
        .expect("command-driven clear is recorded before its published transition")
        .correlation_id
        .clone();
    let negative_applied = entries.iter().any(|entry| {
        entry.kind == AgentDebugEventKind::SessionDiscovery
            && entry.summary.contains("no admissible identity")
            && entry.correlation_id == clear_correlation
    });
    if !negative_applied {
        tokio::time::timeout(WAIT_TIMEOUT, async {
            loop {
                let event: ServerEvent = read_frame(&mut client)
                    .await
                    .expect("observe the applied post-clear discovery");
                assert!(
                    !matches!(&event,
                        ServerEvent::PaneSessionIdResolved { pane_id: id, session_id, .. }
                        if *id == pane_id && session_id == old_session_id
                    ),
                    "the invalidated transcript cannot rebound while awaiting discovery"
                );
                if matches!(&event,
                    ServerEvent::PaneDebugEntryAppended { pane_id: id, entry }
                    if *id == pane_id
                        && entry.kind == AgentDebugEventKind::SessionDiscovery
                        && entry.summary.contains("no admissible identity")
                        && entry.correlation_id == clear_correlation
                ) {
                    break;
                }
            }
        })
        .await
        .expect("an unresolved correlated discovery must be applied before the next prompt");
    }

    write_frame(
        &mut client,
        &ClientRequest::KeyInput {
            pane_id,
            bytes: b"What is 9 + 14?\r".to_vec(),
            submission: None,
        },
    )
    .await
    .expect("submit the first prompt in the new Codex rollout");
    let replacement_resolution = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved {
                pane_id: changed_id,
                session_id,
                ..
            } if *changed_id == pane_id && session_id == new_session_id
        )
    })
    .await;
    let ServerEvent::PaneSessionIdResolved {
        process_id: replacement_process_id,
        title_generation: replacement_title_generation,
        ..
    } = replacement_resolution
    else {
        unreachable!("predicate only matches PaneSessionIdResolved");
    };
    assert_eq!(replacement_process_id, initial_process_id);
    assert!(
        replacement_title_generation >= clear_title_generation,
        "the replacement session must carry a generation at or beyond the /clear fence \
         {clear_title_generation}, got {replacement_title_generation}"
    );

    write_frame(
        &mut client,
        &ClientRequest::GetPaneDebugLog {
            pane_id,
            after_sequence: None,
        },
    )
    .await
    .expect("request the complete Codex transition history");
    let debug_event = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneDebugLogSnapshot {
                pane_id: changed_id,
                ..
            } if *changed_id == pane_id
        )
    })
    .await;
    let ServerEvent::PaneDebugLogSnapshot { entries, .. } = debug_event else {
        unreachable!("predicate only matches PaneDebugLogSnapshot");
    };
    let session_clear = entries
        .iter()
        .find(|entry| {
            entry.kind == AgentDebugEventKind::SessionCleared
                && entry.summary.contains("submitted command")
        })
        .expect("history contains the command-driven identity invalidation");
    let replacement = entries
        .iter()
        .find(|entry| {
            entry.kind == AgentDebugEventKind::SessionResolved
                && entry.fields.iter().any(|field| {
                    field.label == "Accepted session ID" && field.value == new_session_id
                })
        })
        .expect("history contains the project-verified replacement identity");
    let unresolved_transition_discovery = entries
        .iter()
        .find(|entry| {
            entry.kind == AgentDebugEventKind::SessionDiscovery
                && entry.summary.contains("no admissible identity")
                && entry.correlation_id == session_clear.correlation_id
        })
        .expect("history contains the unresolved post-clear discovery window");
    let replacement_discovery = entries
        .iter()
        .find(|entry| {
            entry.kind == AgentDebugEventKind::SessionDiscovery
                && entry.summary.contains("project-verified identity")
                && entry.fields.iter().any(|field| {
                    field.label == "Session ID after check" && field.value == new_session_id
                })
        })
        .expect("history contains the complete replacement discovery trace");
    assert!(session_clear.fields.iter().any(|field| {
        field.label == "session ID before invalidation" && field.value == old_session_id
    }));
    assert!(session_clear
        .fields
        .iter()
        .any(|field| { field.label == "submitted transition command" && field.value == "/clear" }));
    assert!(session_clear.fields.iter().any(|field| {
        field.label == "invalidation rule"
            && field.value.contains("Claude or Codex")
            && field.value.contains("fresh ilium session identity")
    }));
    assert!(replacement.fields.iter().any(|field| {
        field.label == "Replaced invalidated session ID" && field.value == old_session_id
    }));
    assert!(unresolved_transition_discovery.fields.iter().any(|field| {
        field.label == "Excluded session IDs"
            && field.value.contains(old_session_id)
            && field.value.contains("invalidated")
    }));
    assert!(unresolved_transition_discovery
        .fields
        .iter()
        .any(|field| { field.label == "Session ID after check" && field.value == "none" }));
    assert!(replacement_discovery
        .fields
        .iter()
        .any(|field| { field.label == "Provider under check" && field.value == "Codex" }));
    assert!(replacement_discovery.fields.iter().any(|field| {
        field.label == "Agent PID under check"
            && initial_process_id.is_some_and(|process_id| field.value == process_id.to_string())
    }));
    assert!(replacement_discovery.fields.iter().any(|field| {
        field.label == "Canonical project boundary"
            && field.value == server.project_cwd.to_string_lossy()
    }));
    assert!(replacement_discovery.fields.iter().any(|field| {
        field.label == "Phase: Open transcript descriptors"
            && field.value.contains(old_session_id)
            && field.value.contains(new_session_id)
    }));
    assert!(session_clear.correlation_id.is_some());
    assert_eq!(replacement.correlation_id, session_clear.correlation_id);
    assert_eq!(
        replacement_discovery.correlation_id,
        session_clear.correlation_id
    );
    assert!(entries.iter().any(|entry| {
        entry.kind == AgentDebugEventKind::PromptSubmitted
            && entry.correlation_id == session_clear.correlation_id
            && entry.fields.iter().any(|field| {
                field.label == "session lifecycle decision" && field.value.contains("Codex")
            })
    }));

    let mut reattached_client = server.connect().await;
    write_frame(
        &mut reattached_client,
        &ClientRequest::Attach {
            session: "live-codex-clear-session-transition-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("reattach after the Codex session transition");
    let replayed_resolution = expect_event(&mut reattached_client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::PaneSessionIdResolved {
                pane_id: changed_id,
                session_id,
                process_id,
                title_generation,
                ..
            } if *changed_id == pane_id
                && session_id == new_session_id
                && *process_id == initial_process_id
                // The replay carries whatever generation the live resolution did.
                && *title_generation == replacement_title_generation
        )
    })
    .await;
    assert!(matches!(
        replayed_resolution,
        ServerEvent::PaneSessionIdResolved { .. }
    ));

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("write KillSession request");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// End-to-end proof of the "resume full session" auto-answer feature: a
/// real fake-`claude` process (spawned by absolute path, per this file's
/// module docs) renders the exact captured dialog at the bottom of its
/// screen, the real detection loop's `ilium_detect::interstitial_prompt_response`
/// call recognizes it, and the real `runtime.session.write` path -- not a
/// mock -- injects the single `2` keystroke into the pty. The fixture
/// script itself, running in raw pty mode exactly like the real dialog,
/// proves which byte actually arrived by echoing `AUTO_RESUME_OK` only if
/// it was `2`.
#[tokio::test]
async fn claude_resume_full_session_prompt_is_auto_answered() {
    let fake_bin_dir = tempfile::tempdir().expect("create tempdir for the fake claude binary");
    let fake_claude_path = write_resume_prompt_fake_claude_binary(fake_bin_dir.path());

    let detection_config = DetectionConfig {
        working_poll_interval: Duration::from_millis(100),
        idle_poll_interval: Duration::from_millis(100),
        auto_answer_interstitial_prompts: true,
    };
    let mut server =
        TestServer::start_with_detection_config("auto-resume-prompt-test", detection_config).await;
    let mut client = server.connect().await;

    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: "auto-resume-prompt-test".to_string(),
            hello: Default::default(),
        },
    )
    .await
    .expect("attach to the auto-resume-prompt session");
    read_initial_state(&mut client, Duration::from_secs(5)).await;

    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(fake_claude_path.to_string_lossy().to_string()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .expect("start the fake claude resume-prompt process");

    let confirmation = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        matches!(
            event,
            ServerEvent::ScreenUpdate { bytes, .. }
                if String::from_utf8_lossy(bytes).contains("AUTO_RESUME_OK")
                    || String::from_utf8_lossy(bytes).contains("AUTO_RESUME_UNEXPECTED")
        )
    })
    .await;
    let ServerEvent::ScreenUpdate { bytes, .. } = confirmation else {
        unreachable!("predicate only matches ScreenUpdate");
    };
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("AUTO_RESUME_OK"),
        "expected the detection loop to auto-send exactly \"2\" with no \
         trailing Enter, matching the real dialog's own no-Enter-needed \
         behavior verified live; fixture reported: {text}"
    );

    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .expect("stop the auto-resume-prompt session");
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// Real process identity, live PTY parsing, background scheduling, unchanged
/// classification refresh and attach replay must all agree on this idle screen.
#[tokio::test]
async fn unopened_claude_with_truncated_custom_footer_stays_idle_and_refreshes_observations() {
    let fake_bin_dir = tempfile::tempdir().expect("isolated Claude fixture directory");
    let claude = install(
        fake_bin_dir.path(),
        "claude",
        &FixtureBehavior::StaticScreen {
            text: include_str!(
                "../../ilium-detect/tests/fixtures/claude_idle_truncated_custom_footer.txt"
            )
            .to_string(),
        },
    );
    let session = "background-claude-footer-freshness";
    let mut server = TestServer::start_with_detection_config(
        session,
        DetectionConfig {
            working_poll_interval: Duration::from_millis(100),
            idle_poll_interval: Duration::from_millis(100),
            auto_answer_interstitial_prompts: true,
        },
    )
    .await;
    let mut client = server.connect().await;
    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: session.to_string(),
            hello: Default::default(),
        },
    )
    .await
    .unwrap();
    read_initial_state(&mut client, Duration::from_secs(5)).await;
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(claude.path.to_string_lossy().to_string()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .unwrap();
    let ServerEvent::TreeSnapshot(tree) =
        expect_event(&mut client, Duration::from_secs(5), |event| {
            matches!(event, ServerEvent::TreeSnapshot(_))
        })
        .await
    else {
        unreachable!("tree snapshot predicate");
    };
    let pane_id = first_launch_project_pane(&tree);
    // Deliberately no SetFocusedPane or SubscribePane: this agent is never opened.
    // A static fixture emits only once, so later evidence necessarily covers an
    // unchanged screen and exercises the classifier cache's observation refresh.
    // Unchanged evidence is republished only every third of its 30 s freshness
    // limit (see `ipc/evidence_refresh.rs`), so four observations take ~30 s.
    let last_observed = tokio::time::timeout(WAIT_TIMEOUT * 2, async {
        let mut previous = None;
        let mut successful_checks = 0;
        loop {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("live background detection event");
            let evidence = match event {
                ServerEvent::PaneDetectedStateChanged {
                    pane_id: changed,
                    status,
                    evidence,
                } if changed == pane_id => {
                    assert_eq!(status, evidence.applied_status);
                    Some(evidence)
                }
                ServerEvent::PaneDetectionEvidenceChanged {
                    pane_id: changed,
                    evidence,
                } if changed == pane_id => Some(evidence),
                ServerEvent::PaneStatusChanged {
                    pane_id: changed,
                    status: PaneStatus::Agent(agent),
                } if changed == pane_id => {
                    assert_eq!(
                        agent.turn,
                        ilium_core::AgentTurn::Idle,
                        "unopened idle Claude must never recur as Working"
                    );
                    None
                }
                _ => None,
            };
            let Some(evidence) = evidence else {
                continue;
            };
            let PaneStatus::Agent(agent) = &evidence.applied_status else {
                continue;
            };
            assert_eq!(agent.class, ilium_core::AgentClass::Claude);
            assert_eq!(
                agent.turn,
                ilium_core::AgentTurn::Idle,
                "truncated footer is not live activity"
            );
            assert!(
                !agent.completion_unread,
                "initial idle observation must not invent a completed turn"
            );
            assert_eq!(evidence.stale_after_millis, 30_000);
            assert!(evidence.observed_at_unix_millis > 0);
            if let Some(previous) = previous {
                assert!(
                    evidence.observed_at_unix_millis > previous,
                    "unchanged background checks must refresh successful observation time"
                );
            }
            previous = Some(evidence.observed_at_unix_millis);
            successful_checks += 1;
            if successful_checks == 4 {
                break evidence.observed_at_unix_millis;
            }
        }
    })
    .await
    .expect("four successful background checks without opening the agent");
    let mut reattached = server.connect().await;
    write_frame(
        &mut reattached,
        &ClientRequest::Attach {
            session: session.to_string(),
            hello: Default::default(),
        },
    )
    .await
    .unwrap();
    let (_, events) = read_initial_state(&mut reattached, Duration::from_secs(5)).await;
    let replayed = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::PaneStateSnapshot {
                detection_evidence, ..
            } => detection_evidence
                .iter()
                .find(|(id, _)| *id == pane_id)
                .map(|(_, evidence)| evidence),
            _ => None,
        })
        .expect("reattach includes the background agent's existing successful observation");
    assert!(replayed.observed_at_unix_millis >= last_observed);
    assert_eq!(replayed.stale_after_millis, 30_000);
    assert!(
        matches!(&replayed.applied_status, PaneStatus::Agent(agent) if agent.turn == ilium_core::AgentTurn::Idle)
    );
    // If another scheduled check raced attach, its evidence must also exist
    // on the original connection. A snapshot must never mint receipt time.
    if replayed.observed_at_unix_millis != last_observed {
        let replayed_at = replayed.observed_at_unix_millis;
        tokio::time::timeout(WAIT_TIMEOUT, async {
            loop {
                let event: ServerEvent = read_frame(&mut client).await.expect("original observation stream");
                let evidence = match event {
                    ServerEvent::PaneDetectionEvidenceChanged { pane_id: changed, evidence }
                    | ServerEvent::PaneDetectedStateChanged { pane_id: changed, evidence, .. } if changed == pane_id => evidence,
                    _ => continue,
                };
                if evidence.observed_at_unix_millis >= replayed_at {
                    assert_eq!(evidence.observed_at_unix_millis, replayed_at, "attach must replay an actual successful observation, not a new receipt timestamp");
                    break;
                }
            }
        }).await.expect("attach evidence matches the original server observation stream");
    }
    write_frame(&mut client, &ClientRequest::KillSession)
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server.server_task).await;
}

/// A turn that starts by itself (goal continuation, background-task
/// notification) sends no keystroke, so only its PTY output can tell the
/// server the idle, unfocused agent became active. With a 600 s idle interval
/// the agent tier still caps at 15 s, so the wake must beat that ceiling by a
/// wide margin to count.
#[tokio::test]
async fn idle_unfocused_agent_that_starts_a_turn_by_itself_is_seen_working_quickly() {
    let fake_bin_dir = tempfile::tempdir().expect("isolated fixture directory");
    let start_marker = fake_bin_dir.path().join("start-marker");
    let codex = install(
        fake_bin_dir.path(),
        "codex",
        &FixtureBehavior::IdleThenWorkingOnMarker {
            marker_path: start_marker.clone(),
        },
    );
    let session = "self-started-turn-wake";
    let server = TestServer::start_with_detection_config(
        session,
        DetectionConfig {
            working_poll_interval: Duration::from_secs(10),
            idle_poll_interval: Duration::from_secs(600),
            auto_answer_interstitial_prompts: true,
        },
    )
    .await;
    let mut client = server.connect().await;
    write_frame(
        &mut client,
        &ClientRequest::Attach {
            session: session.to_string(),
            hello: Default::default(),
        },
    )
    .await
    .unwrap();
    read_initial_state(&mut client, Duration::from_secs(5)).await;
    write_frame(
        &mut client,
        &ClientRequest::NewPane {
            request_id: 0,
            parent_group: ROOT_ID,
            kind: NewPaneKind::Command(codex.path.to_string_lossy().to_string()),
            working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
        },
    )
    .await
    .unwrap();
    let ServerEvent::TreeSnapshot(tree) =
        expect_event(&mut client, Duration::from_secs(5), |event| {
            matches!(event, ServerEvent::TreeSnapshot(_))
        })
        .await
    else {
        unreachable!("tree snapshot predicate");
    };
    let pane_id = first_launch_project_pane(&tree);
    // Deliberately never focused: the pane sits in the slow tier.
    let is_turn = |event: &ServerEvent, wanted: ilium_core::AgentTurn| {
        matches!(
            event,
            ServerEvent::PaneDetectedStateChanged { pane_id: changed, status, .. }
                if *changed == pane_id
                    && matches!(status, PaneStatus::Agent(agent) if agent.turn == wanted)
        )
    };
    let _ = expect_event(&mut client, WAIT_TIMEOUT, |event| {
        is_turn(event, ilium_core::AgentTurn::Idle)
    })
    .await;

    std::fs::write(&start_marker, b"go").expect("start the self-started turn");
    let started = std::time::Instant::now();
    let mut timeline = Vec::new();
    let seen_working = tokio::time::timeout(WAIT_TIMEOUT, async {
        loop {
            let event: ServerEvent = read_frame(&mut client)
                .await
                .expect("live background detection event");
            if let ServerEvent::PaneDetectedStateChanged {
                pane_id: changed,
                status,
                ..
            } = &event
            {
                if *changed == pane_id {
                    timeline.push(format!("{:?}: {status:?}", started.elapsed()));
                    if is_turn(&event, ilium_core::AgentTurn::Working) {
                        return started.elapsed();
                    }
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never seen Working; state changes: {timeline:#?}"));
    assert!(
        seen_working < Duration::from_secs(5),
        "a self-started turn took {seen_working:?} to show as Working; state changes: {timeline:#?}"
    );
}
