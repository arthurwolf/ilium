//! Applies incoming `ServerEvent`s to `App`'s render-cache state. This is
//! the one place the client-local `tree`/`panes` maps are ever written to
//! from network input -- see `app.rs`'s module docs for why that's the
//! only kind of write they ever get (everything else flows the other way,
//! as a `ClientRequest`).

use ilium_core::{NodeId, NodeKind, PaneContentKind, PaneStatus};
use ilium_ipc::{PromptSubmissionSource, ServerEvent};

use crate::app::{App, PaneRuntime};
use crate::terminal_view::TerminalView;
use crate::trigger_settings::{event_for_sound, TriggerEvent, TriggerOccurrence};

/// How a new authoritative tree snapshot affects the current sidebar
/// selection. Keeping the removed-without-successor state explicit ensures a
/// stale widget path is cleared even when the session became empty.
enum SelectionReconciliation {
    Unchanged,
    Removed(Option<NodeId>),
}

/// Applies one `ServerEvent` to `app`. Called from the connection task's
/// read loop for every frame it decodes. Returns what this event means for
/// the automatic-work trigger occurrence represented by this event, when
/// there is one. State is always applied before the occurrence is returned.
pub fn apply(app: &mut App, event: ServerEvent) -> Option<TriggerOccurrence> {
    let tracks_usage_ownership = matches!(
        &event,
        ServerEvent::TreeSnapshot(_)
            | ServerEvent::PaneStatusChanged { .. }
            | ServerEvent::PaneSessionIdResolved { .. }
            | ServerEvent::PaneSessionIdCleared { .. }
    );
    let occurrence = match event {
        ServerEvent::StatusScreenObserved(observation) => {
            if app.tree.get(observation.pane_id).is_some()
                && app.custom_status_screen_observations.update(observation)
            {
                app.bump_tree_version();
            }
            None
        }
        ServerEvent::StatusScreenWatchesRejected(rejection) => {
            // Only a refusal of the current revision matters; its watches
            // then stay Unknown (never false) until the rules change.
            let message = rejection.message.clone();
            if app.custom_status_screen_observations.reject(rejection) {
                tracing::warn!(%message, "server refused the status screen watches");
                app.status_message = Some(format!("Screen pattern refused: {message}"));
                app.status_message_retention = app.processing_derivation_retention.clone();
                app.bump_tree_version();
            }
            None
        }
        ServerEvent::PaneRecentActivity {
            pane_id,
            revision,
            age_millis,
        } => {
            let replace = app
                .recent_tree_activity
                .get(&pane_id)
                .is_none_or(|(current, _)| revision > *current);
            if replace && app.tree.get(pane_id).is_some() {
                let now = std::time::Instant::now();
                // Live observations are coalesced for at most one second by
                // the server. Retain that window so the client never hides a
                // pane before the last unbroadcast output has expired.
                let observed_at = if age_millis == 0 {
                    now.checked_add(std::time::Duration::from_secs(1))
                        .unwrap_or(now)
                } else {
                    now.checked_sub(std::time::Duration::from_millis(age_millis))
                        .unwrap_or(now)
                };
                app.recent_tree_activity
                    .insert(pane_id, (revision, observed_at));
                app.bump_tree_version();
            }
            None
        }
        ServerEvent::ResourceObservationFailed { message } => {
            app.resources.observation_failed(message);
            app.bump_tree_version();
            None
        }
        ServerEvent::ResourceSnapshot {
            catalog,
            clock,
            local_invocations,
            navigable_reservations,
            active_waits,
            wait_revision,
        } => {
            app.receive_resource_projection(
                catalog,
                clock,
                local_invocations,
                navigable_reservations,
                active_waits,
                wait_revision,
            );
            app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            None
        }
        ServerEvent::ResourceResult { request_id, result } => {
            app.receive_resource_reply(request_id, result.map(|reply| *reply));
            None
        }
        ServerEvent::ResourceWaitChanged {
            pane_id,
            reservation_id,
            wait_revision,
        } => {
            if app
                .resources
                .wait_revision
                .is_some_and(|revision| wait_revision < revision)
            {
                return None;
            }
            app.resources.wait_revision = Some(wait_revision);
            match reservation_id {
                Some(id) => {
                    app.resources.waits.insert(pane_id, id);
                }
                None => {
                    app.resources.waits.remove(&pane_id);
                }
            }
            app.bump_tree_version();
            app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            None
        }
        ServerEvent::PaneCustomAgentIdentity { pane_id, identity } => {
            if let Some(identity) = identity {
                app.custom_agent_panes.insert(pane_id, identity);
            } else {
                app.custom_agent_panes.remove(&pane_id);
            }
            app.bump_tree_version();
            None
        }
        ServerEvent::PaneStateSnapshot {
            tree,
            detection_evidence,
        } => {
            apply_tree_snapshot(app, tree);
            app.pane_detection_evidence = detection_evidence.into_iter().collect();
            // A repair snapshot can replace pane state without a TreeSnapshot.
            // Re-establish screen watches and fence observations from before it.
            app.refresh_custom_status_screen_watches();
            None
        }
        ServerEvent::BlockingErrorsSnapshot { errors } => {
            app.replace_blocking_errors(errors);
            None
        }
        ServerEvent::PaneCreateFinished { request_id, result } => {
            if !app.receive_conversion_replacement(request_id, result.clone()) {
                app.receive_pane_create_finished(request_id, result);
            }
            None
        }
        ServerEvent::AgentDetectionSettingsChanged { request_id, result } => {
            if let Some(request_id) = request_id {
                app.receive_detection_number_reply(request_id, result);
            } else {
                app.apply_agent_detection_settings_result(result);
            }
            None
        }
        ServerEvent::TreeSnapshot(tree) => {
            apply_tree_snapshot(app, tree);
            app.refresh_custom_status_screen_watches();
            None
        }
        ServerEvent::PaneNodeChanged(pane) => {
            // The wire carries one node; locally the update goes through the
            // same snapshot path so selection, pulses and pruning behave
            // exactly as they would for a full snapshot of the same tree.
            let pane_id = pane.id;
            let mut tree = app.tree.clone();
            match tree.replace_pane_in_place(*pane) {
                Ok(()) => apply_tree_snapshot(app, tree),
                Err(error) => {
                    tracing::warn!("dropping PaneNodeChanged for pane {pane_id:?}: {error}");
                }
            }
            None
        }
        ServerEvent::TextTriggersChanged { settings } => {
            app.apply_text_trigger_settings(settings);
            None
        }
        ServerEvent::SessionRecoveryAvailable { pane_count } => {
            let recovery = crate::app::Mode::ConfirmSessionRecovery { pane_count };
            if matches!(app.mode, crate::app::Mode::Normal) {
                app.mode = recovery;
            } else {
                app.push_modal(recovery);
            }
            None
        }
        ServerEvent::PaneProcessTerminated { pane_id, result } => {
            app.apply_remote_pane_process_terminated(pane_id, result.clone());
            app.apply_pane_process_terminated(pane_id, result);
            None
        }
        ServerEvent::SoundPreviewCompleted { succeeded } => {
            app.status_message = Some(if succeeded {
                "Sound preview played".to_string()
            } else {
                "Sound preview failed".to_string()
            });
            None
        }
        ServerEvent::PaneFrozen { pane_id, result } => {
            match result {
                Ok(_) => {
                    app.frozen_panes.insert(pane_id);
                    app.restore_frozen_screen(pane_id);
                }
                Err(error) => {
                    app.frozen_panes.remove(&pane_id);
                    app.discard_frozen_screen_restore(pane_id);
                    app.status_message = Some(format!("Agent freeze failed: {error}"));
                }
            }
            None
        }
        event @ ServerEvent::ScreenUpdate { pane_id, .. } => {
            if app.frozen_panes.contains(&pane_id) {
                return None;
            }
            #[cfg(test)]
            if app.terminal_parsing.is_none() {
                if let ServerEvent::ScreenUpdate {
                    first_sequence,
                    sequence,
                    bytes,
                    ..
                } = event
                {
                    let track = app.tree.get(pane_id).is_some_and(|node| {
                        matches!(
                            node.kind,
                            NodeKind::Pane {
                                content: PaneContentKind::Terminal,
                                status: PaneStatus::PlainShell,
                                ..
                            }
                        )
                    });
                    let evidence =
                        if let Some(PaneRuntime::Terminal(view)) = app.panes.get_mut(&pane_id) {
                            view.apply_live_output_with_evidence(
                                first_sequence,
                                sequence,
                                &bytes,
                                track,
                            )
                        } else {
                            None
                        };
                    app.record_terminal_screen_change(pane_id, evidence);
                }
                return None;
            }
            if let Err(event) = app.submit_terminal_event(event) {
                if !app.release_refused_hidden_terminal_event(&event) {
                    app.pending_terminal_events.push_front(
                        crate::connection::Received::with_retention(
                            *event,
                            app.processing_event_retention.clone(),
                        ),
                    );
                }
            }
            None
        }
        event @ ServerEvent::TerminalSnapshot { .. } => {
            #[cfg(test)]
            if app.terminal_parsing.is_none() {
                if let ServerEvent::TerminalSnapshot {
                    pane_id,
                    through_sequence,
                    bytes,
                    is_complete,
                } = event
                {
                    if let Some(PaneRuntime::Terminal(view)) = app.panes.get_mut(&pane_id) {
                        view.apply_replay(&bytes, through_sequence, is_complete);
                        view.history_paging
                            .snapshot_applied(through_sequence, bytes.len());
                    }
                }
                return None;
            }
            if let Err(event) = app.submit_terminal_event(event) {
                if !app.release_refused_hidden_terminal_event(&event) {
                    app.pending_terminal_events.push_front(
                        crate::connection::Received::with_retention(
                            *event,
                            app.processing_event_retention.clone(),
                        ),
                    );
                }
            }
            None
        }
        event @ ServerEvent::TerminalHistory { .. } => {
            if let ServerEvent::TerminalHistory { pane_id, .. } = &event {
                if let Some(PaneRuntime::Terminal(view)) = app.panes.get_mut(pane_id) {
                    view.history_paging.reply_arrived();
                }
            }
            #[cfg(test)]
            app.terminal_parsing.as_ref()?;
            if let Err(event) = app.submit_terminal_event(event) {
                app.pending_terminal_events.push_front(
                    crate::connection::Received::with_retention(
                        *event,
                        app.processing_event_retention.clone(),
                    ),
                );
            }
            None
        }
        event @ ServerEvent::TerminalReplay { .. } => {
            #[cfg(test)]
            if app.terminal_parsing.is_none() {
                if let ServerEvent::TerminalReplay {
                    pane_id,
                    through_sequence,
                    bytes,
                    is_complete,
                } = event
                {
                    if let Some(PaneRuntime::Terminal(view)) = app.panes.get_mut(&pane_id) {
                        view.apply_replay(&bytes, through_sequence, is_complete);
                    }
                }
                return None;
            }
            if let Err(event) = app.submit_terminal_event(event) {
                if !app.release_refused_hidden_terminal_event(&event) {
                    app.pending_terminal_events.push_front(
                        crate::connection::Received::with_retention(
                            *event,
                            app.processing_event_retention.clone(),
                        ),
                    );
                }
            }
            None
        }
        ServerEvent::PaneDetectedStateChanged {
            pane_id,
            status,
            evidence,
        } => {
            let matches_status = evidence.applied_status == status;
            let occurrence = apply(app, ServerEvent::PaneStatusChanged { pane_id, status });
            if matches_status
                && app.tree.get(pane_id).is_some_and(|node| {
                    matches!(&node.kind, NodeKind::Pane { status, .. } if status == &evidence.applied_status)
                })
            {
                app.pane_detection_evidence.insert(pane_id, evidence);
            } else {
                app.pane_detection_evidence.remove(&pane_id);
                tracing::warn!(?pane_id, "dropping mismatched detector provenance");
            }
            occurrence
        }
        ServerEvent::PaneStatusChanged { pane_id, status } => {
            // Read before `status` moves into `set_pane_status` below. The
            // server already dedups identical consecutive statuses before
            // broadcasting (see `ilium-server`'s `detection` module), but
            // this client-side check is its own independent guard against
            // re-firing `PaneBecameDone` -- and therefore a fresh title
            // inference attempt -- on a `Done` -> `Done` "change" that
            // isn't actually a transition, should that server invariant
            // ever be violated by a future code path.
            let previous_status = app.tree.get(pane_id).and_then(|node| match &node.kind {
                NodeKind::Pane { status, .. } => Some(status),
                NodeKind::Container(_) | NodeKind::Folder { .. } => None,
            });
            let became_agent = matches!(status, PaneStatus::Agent(..))
                && !matches!(previous_status, Some(PaneStatus::Agent(..)));
            let has_live_agent = matches!(status, PaneStatus::Agent(..));
            let transition_event = ilium_sound::event_for_transition(previous_status, &status)
                .and_then(event_for_sound);
            // Only report `PaneBecameDone` -- and thus trigger a title
            // inference attempt -- if the status actually landed in the
            // tree. If `pane_id` doesn't resolve to a pane here (a status
            // event for a pane this client's tree doesn't know about yet),
            // reporting the transition anyway would be describing a state
            // change that never actually happened.
            match app.tree.set_pane_status(pane_id, status) {
                Ok(()) => {
                    if !has_live_agent {
                        app.agent_binding_observed_at_ms.remove(&pane_id);
                    }
                    if app.pane_detection_evidence.get(&pane_id).is_some_and(|evidence| {
                        app.tree.get(pane_id).is_some_and(|node| {
                            matches!(&node.kind, NodeKind::Pane { status, .. } if status != &evidence.applied_status)
                        })
                    }) {
                        app.pane_detection_evidence.remove(&pane_id);
                    }
                    // Detection reveals controls inside the slot allocated
                    // before interaction; it never changes terminal geometry.
                    if became_agent {
                        app.agent_toolbar_latched_panes.insert(pane_id);
                    }
                    let is_plain_terminal = app.tree.get(pane_id).is_some_and(|node| {
                        matches!(
                            node.kind,
                            NodeKind::Pane {
                                content: PaneContentKind::Terminal,
                                status: PaneStatus::PlainShell,
                                ..
                            }
                        )
                    });
                    if is_plain_terminal {
                        if let Some(PaneRuntime::Terminal(view)) = app.panes.get_mut(&pane_id) {
                            view.synchronize_visible_text_fingerprint();
                        }
                    }
                    // Type ordering distinguishes agents from plain shells;
                    // invalidate structural hit testing when detection changes
                    // that visible rank even though no TreeSnapshot follows.
                    app.bump_tree_version();
                    app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
                    transition_event
                        .or_else(|| {
                            (became_agent && app.agent_session_ids.contains_key(&pane_id))
                                .then_some(TriggerEvent::AgentSessionReady)
                        })
                        .map(|event| TriggerOccurrence::for_pane(event, pane_id))
                }
                Err(error) => {
                    tracing::warn!("dropping PaneStatusChanged for pane {pane_id:?}: {error}");
                    None
                }
            }
        }
        ServerEvent::PaneResizeRejected {
            pane_id,
            rows,
            cols,
            message,
        } => {
            app.reject_requested_pane_resize(pane_id, rows, cols);
            tracing::error!(?pane_id, rows, cols, %message, "server rejected a pane resize");
            app.status_message = Some(format!("Server error: {message}"));
            app.status_message_retention = app.processing_derivation_retention.clone();
            None
        }
        ServerEvent::Error { message } => {
            tracing::error!(%message, "server reported a request error");
            app.status_message = Some(format!("Server error: {message}"));
            app.status_message_retention = app.processing_derivation_retention.clone();
            None
        }
        ServerEvent::PaneSessionIdResolved {
            pane_id,
            session_id,
            process_id,
            process_identity_inode,
            title_generation,
            transcript_path,
        } => {
            let prompt_was_visible = app.shows_last_prompt_banner(pane_id);
            // The event proves ownership from receipt onward, not from the
            // beginning of a possibly resumed transcript. A renewal closes
            // the previous interval even when its visible ID is unchanged.
            if process_id.is_some_and(|id| id != 0)
                && process_identity_inode.is_some_and(|inode| inode != 0)
            {
                app.agent_binding_observed_at_ms
                    .insert(pane_id, chrono::Utc::now().timestamp_millis());
            } else {
                app.agent_binding_observed_at_ms.remove(&pane_id);
            }
            // The server can renew a binding after PID reuse without changing
            // the visible values. Neither old evidence nor an in-flight read
            // can be carried across that boundary.
            app.session_goals.invalidate(pane_id);
            app.claude_goals.invalidate(pane_id);
            match process_identity_inode {
                Some(inode) => {
                    app.agent_process_identity_inode.insert(pane_id, inode);
                }
                None => {
                    app.agent_process_identity_inode.remove(&pane_id);
                }
            }
            app.agent_title_generations
                .insert(pane_id, title_generation);
            match process_id {
                Some(process_id) => {
                    app.agent_process_ids.insert(pane_id, process_id);
                }
                None => {
                    app.agent_process_ids.remove(&pane_id);
                }
            }
            let changed = app.agent_session_ids.get(&pane_id) != Some(&session_id);
            if app.agent_session_ids.contains_key(&pane_id) {
                app.invalidate_last_prompt_transcript(pane_id, changed);
            }
            match transcript_path {
                Some(transcript_path) => {
                    app.agent_transcript_paths.insert(pane_id, transcript_path);
                }
                None => {
                    app.agent_transcript_paths.remove(&pane_id);
                }
            }
            let previous_session_id = app.agent_session_ids.insert(pane_id, session_id);
            if changed {
                // A `/resume` can replace the agent session inside the same
                // terminal pane. The old title describes another transcript.
                app.inferred_title_session_ids.remove(&pane_id);
                // A prior worker cannot be cancelled safely, but it carries
                // its own session ID and will be discarded on completion.
                // Clearing this pane-level display guard lets the new
                // session start its own worker immediately.
                app.titles_loading.remove(&pane_id);
                // `title_inference_attempts` is keyed by `(pane_id,
                // session_id)`, not by `pane_id` alone, so `apply_tree_snapshot`'s
                // `live_pane_ids`-based pruning never reaches an entry for a
                // session this pane has since moved on from -- the pane
                // itself is still live. A pane that gets `/resume`d
                // repeatedly over a long-running client session would
                // otherwise accumulate one stale attempt-counter entry per
                // past session for as long as the pane stays open. Drop the
                // previous session's entry here, the one place that already
                // knows it just became unreachable.
                if let Some(previous_session_id) = previous_session_id {
                    app.title_inference_attempts
                        .remove(&(pane_id, previous_session_id));
                }
            }
            if prompt_was_visible != app.shows_last_prompt_banner(pane_id) {
                app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            }
            (changed
                && app.tree.get(pane_id).is_some_and(|node| {
                    matches!(
                        node.kind,
                        NodeKind::Pane {
                            status: PaneStatus::Agent(..),
                            ..
                        }
                    )
                }))
            .then_some(TriggerOccurrence::for_pane(
                TriggerEvent::AgentSessionReady,
                pane_id,
            ))
        }
        ServerEvent::PaneSessionIdCleared {
            pane_id,
            title_generation,
        } => {
            let prompt_was_visible = app.shows_last_prompt_banner(pane_id);
            app.invalidate_last_prompt_transcript(pane_id, true);
            app.session_goals.invalidate(pane_id);
            app.claude_goals.invalidate(pane_id);
            app.agent_title_generations
                .insert(pane_id, title_generation);
            app.agent_process_ids.remove(&pane_id);
            app.agent_binding_observed_at_ms.remove(&pane_id);
            app.agent_process_identity_inode.remove(&pane_id);
            app.agent_transcript_paths.remove(&pane_id);
            if let Some(previous_session_id) = app.agent_session_ids.remove(&pane_id) {
                app.title_inference_attempts
                    .remove(&(pane_id, previous_session_id));
            }
            app.inferred_title_session_ids.remove(&pane_id);
            app.titles_loading.remove(&pane_id);
            if prompt_was_visible != app.shows_last_prompt_banner(pane_id) {
                app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            }
            None
        }
        ServerEvent::PaneSessionTitleCleared {
            pane_id,
            title_generation,
        } => {
            app.agent_title_generations
                .insert(pane_id, title_generation);
            if let Some(session_id) = app.agent_session_ids.get(&pane_id) {
                app.title_inference_attempts
                    .retain(|(candidate_pane, candidate_session), _| {
                        *candidate_pane != pane_id || candidate_session != session_id
                    });
            }
            app.inferred_title_session_ids.remove(&pane_id);
            app.titles_loading.remove(&pane_id);
            None
        }
        ServerEvent::PaneEditorPathResolved { pane_id, path } => {
            let Some(path) = path else {
                app.status_message = Some("Restored editor has no file path".to_string());
                return None;
            };
            if let Err(error) = app.remember_editor_path(pane_id, path) {
                app.status_message = Some(error);
                return None;
            }
            load_restored_editor(app, pane_id);
            None
        }
        ServerEvent::InitialStateSyncComplete => {
            app.is_initial_state_sync_complete = true;
            app.reconcile_agent_setup_prompts();
            app.maybe_show_agent_setup_prompt();
            Some(TriggerOccurrence::global(TriggerEvent::StartupComplete))
        }
        ServerEvent::PanePromptSubmitted { pane_id, source } => {
            let is_agent = source == PromptSubmissionSource::InitialAgentPrompt
                || app.tree.get(pane_id).is_some_and(|node| {
                    matches!(
                        node.kind,
                        NodeKind::Pane {
                            status: PaneStatus::Agent(..),
                            ..
                        }
                    )
                });
            if is_agent {
                Some(TriggerOccurrence::for_pane(
                    TriggerEvent::AgentPromptSubmitted,
                    pane_id,
                ))
            } else if crate::terminal_title_inference::terminal_ready_for_retitle(app, pane_id) {
                let count = app.enter_press_counts.entry(pane_id).or_insert(0);
                *count += 1;
                if *count >= crate::terminal_title_inference::RETITLE_ENTER_INTERVAL {
                    *count = 0;
                    Some(TriggerOccurrence::for_pane(
                        TriggerEvent::TerminalActivityCheckpoint,
                        pane_id,
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        }
        // The runtime event loop intercepts this event to synchronize the
        // process writer before applying the UI value. Keeping this state-only
        // branch makes direct render-cache callers and exhaustive tests obey
        // the same visible contract without creating an IPC echo loop.
        ServerEvent::DebugLoggingChanged { enabled } => {
            app.debug_settings.file_logging_enabled = enabled;
            None
        }
        ServerEvent::AgentDebugMenuChanged { enabled } => {
            app.ui_settings.agent_debug_menu_enabled = enabled;
            let is_agent_debug_flow = matches!(
                app.mode,
                crate::app::Mode::AgentDebugLog(_) | crate::app::Mode::AgentDebugSavePath(..)
            ) || app
                .modal_stack
                .iter()
                .any(|mode| matches!(mode, crate::app::Mode::AgentDebugLog(_)));
            if !enabled {
                app.remove_agent_debug_action_from_terminal_menu();
            }
            if !enabled && is_agent_debug_flow {
                app.close_modal_flow();
            }
            None
        }
        ServerEvent::PaneDebugLogSnapshot {
            pane_id,
            through_sequence,
            retained_from_sequence,
            dropped_entry_count,
            entries,
        } => {
            let cache = app.agent_debug_logs.entry(pane_id).or_default();
            for entry in entries {
                cache.log.merge_synced_entry(entry);
            }
            // `merge_synced_entry` already enforces the same
            // count/byte-budget retention the server itself applies, but a
            // reconciled snapshot also carries the server's authoritative
            // `retained_from_sequence`, so apply it directly rather than
            // trusting only the client's own approximate byte accounting.
            // This goes through `retain_from_sequence` (not a direct filter
            // on `entries`) so `retained_approximate_bytes` stays correct --
            // otherwise a later live append's retention pass could try to
            // evict from an already-empty vector and panic.
            cache.log.retain_from_sequence(retained_from_sequence);
            cache.through_sequence = cache.through_sequence.max(through_sequence);
            cache.log.dropped_entry_count = cache.log.dropped_entry_count.max(dropped_entry_count);
            cache.has_loaded_retained_history = true;
            cache.is_loading = false;
            None
        }
        ServerEvent::PaneDebugEntryAppended { pane_id, entry } => {
            let cache = app.agent_debug_logs.entry(pane_id).or_default();
            cache.through_sequence = cache.through_sequence.max(entry.sequence);
            // `PaneDebugLog::merge_synced_entry` enforces the same
            // `MAXIMUM_AGENT_DEBUG_ENTRIES`/`_BYTES` retention on this
            // live-append path that the snapshot branch above enforces on
            // replay, so a pane whose debug log the operator never opens
            // still cannot accumulate broadcasts unbounded for the life of
            // the pane.
            cache.log.merge_synced_entry(entry);
            None
        }
        ServerEvent::PaneDetectionEvidenceChanged { pane_id, evidence } => {
            if app.tree.get(pane_id).is_some_and(|node| {
                matches!(&node.kind, NodeKind::Pane { status, .. } if status == &evidence.applied_status)
            }) {
                app.pane_detection_evidence.insert(pane_id, evidence);
            }
            None
        }
        ServerEvent::NodeActivityChanged {
            node_id,
            activity_revision,
        } => {
            app.apply_node_activity(node_id, activity_revision);
            None
        }
        ServerEvent::NodeFocusCheckpointChanged {
            node_id,
            activity_revision,
        } => {
            app.apply_node_focus_checkpoint(node_id, activity_revision);
            None
        }
        ServerEvent::ProjectRestructureApplied {
            project_id,
            checkpoint_activity_revisions,
        } => {
            app.confirm_project_restructure_applied(project_id, &checkpoint_activity_revisions);
            None
        }
        ServerEvent::ProjectRestructureRejected {
            project_id,
            message,
        } => {
            app.reject_project_restructure(project_id, message);
            None
        }
        ServerEvent::PaneLastPromptChanged {
            pane_id,
            last_prompt,
        } => {
            app.record_last_prompt(pane_id, last_prompt.as_deref());
            if let Err(error) = app.tree.set_last_prompt(pane_id, last_prompt) {
                tracing::warn!("dropping PaneLastPromptChanged for pane {pane_id:?}: {error}");
            }
            app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            None
        }
        ServerEvent::PaneProgressChanged {
            pane_id,
            progress_monitors,
        } => {
            if let Err(error) = app.tree.replace_pane_progress(pane_id, progress_monitors) {
                tracing::warn!("dropping PaneProgressChanged for pane {pane_id:?}: {error}");
            }
            app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
            None
        }
        ServerEvent::ProgressMonitorEnabledChanged { enabled } => {
            if app.ui_settings.progress_monitor_enabled != enabled {
                app.ui_settings.progress_monitor_enabled = enabled;
                app.resize_displayed_panes(ilium_ipc::PaneResizeCause::UserInterfaceSettings);
            }
            None
        }
        ServerEvent::ProgressMonitorCheckCompleted { .. }
        | ServerEvent::ProgressMonitorSetCompleted { .. }
        | ServerEvent::ProgressMonitorStatusReported { .. }
        | ServerEvent::ProgressMonitorCleared { .. }
        | ServerEvent::ProgressWaitCompleted { .. }
        | ServerEvent::VoiceTextResult { .. } => {
            // These replies have no attached-client presentation state yet.
            None
        }
        ServerEvent::PaneGitStatusChanged { pane_id, status } => {
            app.workspace_git_statuses.insert(pane_id, status);
            None
        }
        ServerEvent::WorkspaceRemoved { pane_id, .. } => {
            app.workspace_git_statuses.remove(&pane_id);
            app.status_message = Some("Worktree removed".to_string());
            None
        }
        ServerEvent::RepoFactsReported {
            request_id,
            project,
            result,
        } => {
            app.receive_repo_facts(request_id, project, result);
            None
        }
        ServerEvent::WorkspaceCreateProgress { request_id, stage } => {
            app.receive_workspace_create_progress(request_id, stage);
            None
        }
        ServerEvent::WorkspaceCreated {
            request_id,
            pane_id,
        } => {
            app.receive_workspace_created(request_id, pane_id);
            None
        }
        ServerEvent::WorkspaceCreateFailed { request_id, error } => {
            app.receive_workspace_create_failed(request_id, error);
            None
        }
        ServerEvent::WorkspaceRemovalBlocked { reasons, .. } => {
            app.status_message = Some(format!("Worktree retained: {}", reasons.join("; ")));
            app.status_message_retention = app.processing_derivation_retention.clone();
            None
        }
        ServerEvent::WorkspaceInventoryReported {
            request_id,
            project,
            result,
        } => {
            app.receive_worktree_inventory(request_id, project, result);
            None
        }
        ServerEvent::WorkspacePruneCompleted {
            request_id,
            project,
            target,
            result,
        } => {
            app.receive_worktree_prune(request_id, project, target, result);
            None
        }
        ServerEvent::WorkspaceCloseOfferReported {
            request_id,
            pane_id,
            can_offer,
        } => {
            app.receive_workspace_close_offer(request_id, pane_id, can_offer);
            None
        }
        ServerEvent::Polling { request_id, reply } => {
            app.receive_polling_reply(request_id, reply);
            None
        }
        // One-shot recap consumers own this direct reply; it is not UI state.
        ServerEvent::PaneRecapScreen { .. }
        | ServerEvent::PollingEvidence { .. }
        | ServerEvent::MonitoringEvents { .. }
        | ServerEvent::MonitoringAck { .. }
        | ServerEvent::ControlWrite { .. } => None,
        ServerEvent::RecapUpdated {
            pane_id,
            session_id,
            recap_generation,
            trigger,
            short,
            long,
        } => {
            app.recap.observe_update(
                pane_id,
                crate::recap_state::StoredRecap {
                    session_id,
                    recap_generation,
                    trigger,
                    short,
                    long,
                },
            );
            None
        }
        // Plugin traffic is consumed by the client plugin host, not by the render cache.
        ServerEvent::Plugin(_) | ServerEvent::Contributions(_) | ServerEvent::Rejected(_) => None,
        ServerEvent::AntigravityStatuslineCompleted { .. } => None,
        ServerEvent::ScreenPreview {
            pane_id,
            through_sequence,
            bytes,
        } => {
            app.apply_screen_preview(pane_id, through_sequence, &bytes);
            None
        }
        ServerEvent::VoiceTextOffered {
            request_id,
            sentences,
            start_voice,
        } => {
            // Sent to this connection alone because it registered as the
            // voice host; the async loop that owns the voice actor answers.
            app.receive_voice_text_offer(request_id, sentences, start_voice);
            None
        }
    };
    if tracks_usage_ownership {
        app.sync_weekly_usage_history(chrono::Utc::now().timestamp_millis());
    }
    occurrence
}

/// Replaces the render-cache tree wholesale and reconciles `app.panes`
/// against it: a pane id present in the new tree but missing from
/// `app.panes` gets a fresh local runtime created (a blank `TerminalView`
/// for a PTY-backed pane, at `last_known_pane_size`), and a pane id no
/// longer present in the tree has its local runtime dropped.
///
/// Editor pane runtimes are the one exception: an editor's `EditorPane`
/// holds live, client-local buffer state (unsaved edits, cursor position,
/// undo history) the server's tree snapshot has no way to reconstruct --
/// it only knows the node exists and its display name (the tree carries
/// no file path at all). A new editor node this client itself just asked
/// the server to create is loaded from disk here via
/// `App::take_matching_pending_editor_open_from_node` (matched by basename -- see
/// that field's doc comment) and focused, the same "open and jump to the
/// new pane" behavior the pre-client/server design had. An editor node
/// this client did *not* request (another attached client created it, or
/// it existed before this client attached) has no path to load from and
/// renders as an empty placeholder until this client opens it itself --
/// a known limitation of a multi-client session, not papered over with a
/// guess.
fn apply_tree_snapshot(app: &mut App, tree: ilium_core::Tree) {
    let selected_setup_row = match &app.mode {
        crate::app::Mode::Settings(state) if state.tab == crate::app::SettingsTab::Setup => {
            app.agent_setup_rows().get(state.selected_row).cloned()
        }
        _ => None,
    };
    let selection_reconciliation = selection_reconciliation(app, &tree);
    app.track_tree_snapshot_change(&tree);
    app.tree = tree;
    app.recent_tree_activity
        .retain(|node_id, _| app.tree.get(*node_id).is_some());
    // Until the server replays authoritative observations, a newly observed
    // terminal gets one threshold window instead of disappearing immediately.
    let now = std::time::Instant::now();
    for node_id in app.tree.all_ids() {
        if app.tree.get(node_id).is_some_and(|node| {
            matches!(
                &node.kind,
                NodeKind::Pane {
                    content: PaneContentKind::Terminal,
                    ..
                }
            )
        }) {
            app.recent_tree_activity.entry(node_id).or_insert((0, now));
        }
    }
    // Resource snapshots can arrive before the initial tree. Rebuild their
    // display projection against the authoritative tree without resetting the
    // observation clock or changing the retained catalog.
    if let Some(catalog) = &app.resources.catalog {
        app.resources.rows.rebuild(
            &app.tree,
            catalog,
            &app.session_name,
            &app.resources.local_invocations,
            &app.resources.navigable_reservations,
        );
        app.open_new_resource_rows();
    }
    if let Some(selected_setup_row) = selected_setup_row {
        let current_rows = app.agent_setup_rows();
        let replacement_index = current_rows
            .iter()
            .position(|row| row == &selected_setup_row);
        let last_row = current_rows.len().saturating_sub(1);
        if let crate::app::Mode::Settings(state) = &mut app.mode {
            state.selected_row =
                replacement_index.unwrap_or_else(|| state.selected_row.min(last_row));
        }
    }
    app.request_chatroom_reconcile();
    app.restore_expanded_groups();
    app.reconcile_selected_tree_path();
    app.bump_tree_version();
    app.prune_recently_created();

    let live_pane_ids: std::collections::HashSet<_> =
        app.tree.panes().map(|node| node.id).collect();
    app.panes
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.frozen_panes
        .retain(|pane_id| live_pane_ids.contains(pane_id));
    app.custom_agent_panes
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.frozen_screens
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.auto_freeze_since
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.apply_pending_replacement_focus();
    app.terminal_activity.retain_panes(&live_pane_ids);
    app.retain_requested_pane_sizes(&live_pane_ids);
    // Latches every pane currently showing a detected agent so its toolbar
    // row, once reserved, survives a later detection revert back to
    // `PlainShell` -- see `agent_toolbar_latched_panes`'s doc comment for
    // why that latch (rather than reserving purely off live status) is what
    // keeps a real agent PTY from getting resized by detection noise.
    for node in app.tree.panes() {
        if matches!(
            &node.kind,
            ilium_core::NodeKind::Pane {
                status: ilium_core::PaneStatus::Agent(_)
                    | ilium_core::PaneStatus::AgentUnavailable(_),
                ..
            }
        ) {
            app.agent_toolbar_latched_panes.insert(node.id);
        }
    }
    app.agent_toolbar_latched_panes
        .retain(|pane_id| live_pane_ids.contains(pane_id));
    app.agent_toolbar_effort
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    // `NodeId` is never reused (see `ilium_core::Tree`), so every one of
    // these pane-keyed caches would otherwise grow by one entry per pane
    // ever created for the life of the client process -- a slow but
    // genuine leak across long-running sessions with heavy pane churn.
    // Pruned against the same `live_pane_ids` set as `app.panes` above so a
    // closed pane's cached title-inference/session-id state is dropped in
    // the same place its runtime is.
    app.agent_session_ids
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.agent_binding_observed_at_ms.retain(|pane_id, _| {
        app.tree.get(*pane_id).is_some_and(|node| {
            matches!(
                &node.kind,
                NodeKind::Pane {
                    status: PaneStatus::Agent(_),
                    ..
                }
            )
        })
    });
    app.agent_process_ids
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.agent_process_identity_inode
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.restored_editor_paths
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.editor_path_holds
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.editor_path_event_holds
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.editor_load_retry_positions
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.title_inference_attempts
        .retain(|(pane_id, _), _| live_pane_ids.contains(pane_id));
    app.inferred_title_session_ids
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.agent_title_generations
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.enter_press_counts
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.terminal_retitle_content_hashes
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.titles_loading
        .retain(|pane_id| live_pane_ids.contains(pane_id));
    app.pending_manual_retitles
        .retain(|pane_id| live_pane_ids.contains(pane_id));
    app.agent_debug_logs
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    app.pane_detection_evidence
        .retain(|pane_id, _| live_pane_ids.contains(pane_id));
    // Same idea as the pane-keyed caches above, but keyed by project Group
    // id: a project removed from the tree must not leave its restructure
    // job/retry state (and, via `restructure_status_text`, a permanent
    // footer entry) behind for the life of the client process.
    let live_project_ids: std::collections::HashSet<_> =
        app.tree.project_ids().into_iter().collect();
    let restructure_jobs_before = app.project_restructure_jobs.len();
    app.project_restructure_jobs
        .retain(|project_id, _| live_project_ids.contains(project_id));
    app.automatic_restructure_retries
        .retain(|project_id, _| live_project_ids.contains(project_id));
    if app.project_restructure_jobs.len() != restructure_jobs_before {
        // A pruned job may have been the last Queued/Running entry keeping
        // the loading spinner lit, so recompute it from the pruned map
        // rather than leaving a stale "still loading" state behind.
        app.refresh_structure_loading();
    }
    let debug_target_closed = match &app.mode {
        crate::app::Mode::TerminalPaneContextMenu(menu) => !live_pane_ids.contains(&menu.pane_id),
        crate::app::Mode::AgentDebugLog(view) => !live_pane_ids.contains(&view.pane_id),
        crate::app::Mode::AgentDebugSavePath(pane_id, _) => !live_pane_ids.contains(pane_id),
        _ => false,
    } || app.modal_stack.iter().any(|mode| match mode {
        crate::app::Mode::TerminalPaneContextMenu(menu) => !live_pane_ids.contains(&menu.pane_id),
        crate::app::Mode::AgentDebugLog(view) => !live_pane_ids.contains(&view.pane_id),
        crate::app::Mode::AgentDebugSavePath(pane_id, _) => !live_pane_ids.contains(pane_id),
        _ => false,
    });
    if debug_target_closed {
        app.close_modal_flow();
    }
    if app
        .hovered_tree_node
        .is_some_and(|hit| app.tree.get(hit.id).is_none())
    {
        app.hovered_tree_node = None;
    }
    if app
        .hovered_agent_toolbar_action
        .is_some_and(|(pane_id, _)| !live_pane_ids.contains(&pane_id))
    {
        app.hovered_agent_toolbar_action = None;
    }
    if app
        .smart_copy_session
        .as_ref()
        .is_some_and(|session| !live_pane_ids.contains(&session.pane_id))
    {
        app.exit_smart_copy();
        app.status_message = Some("Smart Copy stopped because its pane closed".to_string());
    }

    let (rows, cols) = app.last_known_pane_size;
    // Editors and boards already need a local runtime before they can be
    // presented. Terminal/agent panes now use the same focus path once this
    // client confirms it requested that exact new node.
    let mut newly_opened_pane: Option<NodeId> = None;
    let new_pane_ids: Vec<_> = app
        .tree
        .panes()
        .filter(|node| !app.panes.contains_key(&node.id))
        .map(|node| node.id)
        .collect();
    for pane_id in new_pane_ids {
        let Some(NodeKind::Pane { content, .. }) = app.tree.get(pane_id).map(|node| &node.kind)
        else {
            continue;
        };
        let content = *content;
        match content {
            PaneContentKind::Terminal => {
                app.panes.insert(
                    pane_id,
                    PaneRuntime::Terminal(Box::new(TerminalView::with_scrollback_budget_mib(
                        rows,
                        cols,
                        app.terminal_settings.scrollback_budget_mib,
                    ))),
                );
                if app.take_matching_pending_terminal_focus_from_node(pane_id) {
                    newly_opened_pane = Some(pane_id);
                }
            }
            PaneContentKind::Editor => {
                let pending_open = app
                    .restored_editor_paths
                    .remove(&pane_id)
                    .map(|path| (path, None, None))
                    .or_else(|| {
                        app.take_matching_pending_editor_open_from_node(pane_id)
                            .map(|pending| (pending.path, pending.line, pending.column))
                    });
                let Some((path, line, column)) = pending_open else {
                    continue;
                };
                if app.request_editor_load(pane_id, path, line, column) {
                    newly_opened_pane = Some(pane_id);
                }
            }
            PaneContentKind::Board => {
                if app.request_board_load_from_tree(pane_id) {
                    newly_opened_pane = Some(pane_id);
                }
            }
        }
    }
    app.reconcile_right_panel_target();
    if let Some(pane_id) = newly_opened_pane {
        app.focus_pane(pane_id);
    } else if let SelectionReconciliation::Removed(replacement) = selection_reconciliation {
        if let Some(node_id) = replacement {
            app.activate_tree_successor(node_id);
        } else {
            app.tree_state.select(Vec::new());
            app.leave_pane_focus();
        }
    }
    app.resize_displayed_panes(ilium_ipc::PaneResizeCause::RightPanelPresentation);
    if app.is_initial_state_sync_complete {
        app.reconcile_agent_setup_prompts();
    }
}

/// Chooses the next surviving visible row below a removed selection, falling
/// back to the nearest surviving row above only when the removed row was last.
/// The walk uses the old snapshot because it preserves the closed row's rank.
fn selection_reconciliation(app: &App, new_tree: &ilium_core::Tree) -> SelectionReconciliation {
    let Some(selected_node_id) = app.selected_node_id() else {
        return SelectionReconciliation::Unchanged;
    };
    if new_tree.get(selected_node_id).is_some() {
        return SelectionReconciliation::Unchanged;
    }

    let visible_node_ids = crate::tree_ui::visible_tree_node_ids_ranked(
        &app.tree,
        &app.tree_state,
        app.effective_tree_order(),
        &app.cost_tracker.overlay().ranks,
    );
    let Some(selected_index) = visible_node_ids
        .iter()
        .position(|node_id| *node_id == selected_node_id)
    else {
        return SelectionReconciliation::Removed(None);
    };

    let next_surviving_node = visible_node_ids[selected_index + 1..]
        .iter()
        .copied()
        .find(|node_id| new_tree.get(*node_id).is_some());
    let previous_surviving_node = visible_node_ids[..selected_index]
        .iter()
        .rev()
        .copied()
        .find(|node_id| new_tree.get(*node_id).is_some());

    SelectionReconciliation::Removed(next_surviving_node.or(previous_surviving_node))
}

/// Hydrates one restored editor after its server-owned path arrives. Attach
/// sends the tree first and this event second, but keeping this separate
/// also makes the ordering safe if a later transport change interleaves
/// events differently.
fn load_restored_editor(app: &mut App, pane_id: NodeId) {
    if app.panes.contains_key(&pane_id)
        || !matches!(
            app.tree.get(pane_id).map(|node| &node.kind),
            Some(NodeKind::Pane {
                content: PaneContentKind::Editor,
                ..
            })
        )
    {
        return;
    }
    if !app.editor_path_holds.contains_key(&pane_id) {
        return;
    }
    let Some(path) = app.restored_editor_paths.get(&pane_id).cloned() else {
        return;
    };
    app.request_editor_load(pane_id, path, None, None);
}

#[cfg(test)]
mod tests {
    use ilium_core::{
        AgentActivity, AgentClass, PaneContentKind, RestructureNode, RestructurePlan,
        SplitOrientation, ROOT_ID,
    };
    use ilium_ipc::{
        AgentDebugContext, AgentDebugEntry, AgentDebugEventKind, AgentDebugSeverity,
        AgentDebugSource, ClientRequest,
    };
    use ratatui::layout::{Position, Rect};

    use super::*;
    use crate::terminal_activity::TerminalActivityPhase;

    fn app() -> App {
        App::new("test".to_string(), std::env::temp_dir())
    }

    #[test]
    fn sound_preview_status_changes_only_after_server_completion() {
        let mut app = app();
        app.status_message = Some("Sound preview requested".to_string());

        apply(
            &mut app,
            ServerEvent::SoundPreviewCompleted { succeeded: false },
        );
        assert_eq!(app.status_message.as_deref(), Some("Sound preview failed"));

        apply(
            &mut app,
            ServerEvent::SoundPreviewCompleted { succeeded: true },
        );
        assert_eq!(app.status_message.as_deref(), Some("Sound preview played"));
    }

    #[test]
    fn agent_detection_settings_events_apply_success_and_preserve_rejected_state() {
        let mut app = app();
        let accepted = ilium_ipc::AgentDetectionSettings {
            working_poll_seconds: 7,
            idle_poll_seconds: 0,
            custom_signatures: Vec::new(),
        };
        apply(
            &mut app,
            ServerEvent::AgentDetectionSettingsChanged {
                request_id: None,
                result: Ok(accepted.clone()),
            },
        );
        assert_eq!(app.agent_detection_settings, Some(accepted.clone()));
        assert!(!app.agent_detection_settings_pending);

        app.agent_detection_settings_pending = true;
        apply(
            &mut app,
            ServerEvent::AgentDetectionSettingsChanged {
                request_id: None,
                result: Err(ilium_ipc::AgentDetectionSettingsError {
                    message: "poll interval rejected".to_string(),
                }),
            },
        );
        assert_eq!(app.agent_detection_settings, Some(accepted));
        assert_eq!(
            app.agent_detection_settings_error.as_deref(),
            Some("poll interval rejected")
        );
        assert!(!app.agent_detection_settings_pending);
    }

    #[test]
    fn screen_observations_update_only_current_tree_panes_and_revisions() {
        use ilium_core::status_rule_expression::{
            Condition, Observation, ScreenPattern, ScreenRegion,
        };

        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        let pattern = ScreenPattern {
            pattern: "error".into(),
            ignore_case: false,
            region: ScreenRegion::All,
        };
        let mut rules = ilium_core::status_rule_expression::default_rules();
        let rule = rules
            .rules
            .iter_mut()
            .find(|rule| rule.id == "screen-error-example")
            .unwrap();
        rule.enabled = true;
        rule.any_of[0].all_of[0].condition = Condition::ScreenMatches(pattern.clone());
        app.custom_status_rules = rules;
        let (revision, watches) = app
            .custom_status_screen_observations
            .replace_rules(&app.custom_status_rules);
        let observation = ilium_ipc::StatusScreenObservation {
            pane_id,
            revision,
            screen_generation: 3,
            matched: vec![watches[0].id],
            unknown: vec![],
        };
        let before = app.tree_version;
        apply(
            &mut app,
            ServerEvent::StatusScreenObserved(observation.clone()),
        );
        assert_eq!(
            app.custom_status_screen_observations
                .observe(pane_id, &pattern),
            Observation::True
        );
        assert_ne!(app.tree_version, before);
        let before_stale = app.tree_version;
        apply(
            &mut app,
            ServerEvent::StatusScreenObserved(ilium_ipc::StatusScreenObservation {
                revision: revision.wrapping_sub(1),
                ..observation.clone()
            }),
        );
        apply(
            &mut app,
            ServerEvent::StatusScreenObserved(ilium_ipc::StatusScreenObservation {
                pane_id: NodeId(u64::MAX),
                ..observation
            }),
        );
        assert_eq!(app.tree_version, before_stale);
        let repaired_tree = app.tree.clone();
        apply(
            &mut app,
            ServerEvent::PaneStateSnapshot {
                tree: repaired_tree,
                detection_evidence: Vec::new(),
            },
        );
        assert_eq!(
            app.custom_status_screen_observations
                .observe(pane_id, &pattern),
            Observation::Unknown
        );
        apply(
            &mut app,
            ServerEvent::StatusScreenObserved(ilium_ipc::StatusScreenObservation {
                pane_id,
                revision,
                screen_generation: 4,
                matched: vec![watches[0].id],
                unknown: vec![],
            }),
        );
        assert_eq!(
            app.custom_status_screen_observations
                .observe(pane_id, &pattern),
            Observation::Unknown
        );
    }

    #[test]
    fn a_refused_screen_watch_revision_is_shown_and_stays_unknown() {
        use ilium_core::status_rule_expression::{
            Condition, Observation, ScreenPattern, ScreenRegion,
        };
        let mut app = app();
        let pattern = ScreenPattern {
            pattern: "error".into(),
            ignore_case: false,
            region: ScreenRegion::All,
        };
        let mut rules = ilium_core::status_rule_expression::default_rules();
        let rule = rules
            .rules
            .iter_mut()
            .find(|rule| rule.id == "screen-error-example")
            .unwrap();
        rule.enabled = true;
        rule.any_of[0].all_of[0].condition = Condition::ScreenMatches(pattern.clone());
        app.custom_status_rules = rules;
        let (revision, watches) = app
            .custom_status_screen_observations
            .replace_rules(&app.custom_status_rules);
        // A stale refusal is ignored without a message.
        apply(
            &mut app,
            ServerEvent::StatusScreenWatchesRejected(ilium_ipc::StatusScreenWatchRejection {
                revision: revision.wrapping_sub(1),
                watch_id: None,
                message: "stale".into(),
            }),
        );
        assert!(app.status_message.is_none());
        let before = app.tree_version;
        apply(
            &mut app,
            ServerEvent::StatusScreenWatchesRejected(ilium_ipc::StatusScreenWatchRejection {
                revision,
                watch_id: Some(watches[0].id),
                message: "Invalid screen watch 0".into(),
            }),
        );
        assert_ne!(app.tree_version, before);
        assert!(app
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains("Invalid screen watch 0")));
        assert_eq!(
            app.custom_status_screen_observations.rejected_pattern(),
            Some(&pattern)
        );
        assert_eq!(
            app.custom_status_screen_observations
                .observe(NodeId(1), &pattern),
            Observation::Unknown
        );
    }

    #[test]
    fn recent_activity_replay_cannot_replace_a_newer_live_event() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        apply(
            &mut app,
            ServerEvent::PaneRecentActivity {
                pane_id,
                revision: 8,
                age_millis: 0,
            },
        );
        let latest = app.recent_tree_activity[&pane_id];
        apply(
            &mut app,
            ServerEvent::PaneRecentActivity {
                pane_id,
                revision: 7,
                age_millis: 30_000,
            },
        );
        assert_eq!(app.recent_tree_activity[&pane_id], latest);
        apply(&mut app, ServerEvent::TreeSnapshot(ilium_core::Tree::new()));
        assert!(!app.recent_tree_activity.contains_key(&pane_id));
    }

    #[test]
    fn pane_state_snapshot_replaces_same_status_detector_evidence() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        let status = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None);
        tree.set_pane_status(pane_id, status.clone()).unwrap();
        let evidence = |rule: &str| ilium_ipc::PaneDetectionEvidence {
            observed_at_unix_millis: 1_700_000_000_000,
            stale_after_millis: 30_000,
            applied_status: status.clone(),
            identity: Some(ilium_ipc::DetectionReason {
                rule: rule.to_string(),
                observed: Some("codex".to_string()),
                context: "same process".to_string(),
            }),
            activity: None,
            goal: None,
        };
        apply(
            &mut app,
            ServerEvent::PaneStateSnapshot {
                tree: tree.clone(),
                detection_evidence: vec![(pane_id, evidence("old process"))],
            },
        );
        apply(
            &mut app,
            ServerEvent::PaneStateSnapshot {
                tree: tree.clone(),
                detection_evidence: vec![(pane_id, evidence("new process"))],
            },
        );
        assert_eq!(
            app.pane_detection_evidence[&pane_id]
                .identity
                .as_ref()
                .unwrap()
                .rule,
            "new process"
        );
        let received_evidence = &app.pane_detection_evidence[&pane_id];
        assert_eq!(received_evidence.observed_at_unix_millis, 1_700_000_000_000);
        assert!(
            crate::status_icons::detection_freshness_warning(
                &status,
                Some(received_evidence),
                1_700_000_030_001,
            )
            .is_some(),
            "reattach must preserve the age of a stale server observation"
        );
        apply(
            &mut app,
            ServerEvent::PaneStateSnapshot {
                tree,
                detection_evidence: Vec::new(),
            },
        );
        assert!(!app.pane_detection_evidence.contains_key(&pane_id));
    }

    #[test]
    fn pane_node_changed_updates_one_pane_and_rejects_a_move() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let first_group = tree.add_group(ROOT_ID, "first").unwrap();
        let second_group = tree.add_group(ROOT_ID, "second").unwrap();
        let pane_id = tree
            .add_pane(first_group, "old title", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        let mut renamed = app.tree.get(pane_id).unwrap().clone();
        renamed.name = "new title".to_owned();
        apply(&mut app, ServerEvent::PaneNodeChanged(Box::new(renamed)));
        assert_eq!(app.tree.get(pane_id).unwrap().name, "new title");

        // A pane-only update must never move a pane; a move needs a full
        // snapshot so both parents' child lists change together.
        let mut moved = app.tree.get(pane_id).unwrap().clone();
        moved.parent = Some(second_group);
        moved.name = "moved title".to_owned();
        apply(&mut app, ServerEvent::PaneNodeChanged(Box::new(moved)));
        let pane = app.tree.get(pane_id).unwrap();
        assert_eq!(pane.parent, Some(first_group));
        assert_eq!(pane.name, "new title");
    }

    #[test]
    fn custom_profile_identity_survives_replay_and_is_pruned_with_the_pane() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let first = tree
            .add_pane(group, "one", PaneContentKind::Terminal)
            .unwrap();
        let second = tree
            .add_pane(group, "two", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        for (pane_id, id) in [(first, "one"), (second, "two")] {
            apply(
                &mut app,
                ServerEvent::PaneCustomAgentIdentity {
                    pane_id,
                    identity: Some(ilium_core::custom_agent::CustomAgentIdentity {
                        profile_id: id.into(),
                        base_provider: ilium_core::BuiltinAgentProvider::Claude,
                    }),
                },
            );
        }
        assert_ne!(
            app.custom_agent_panes[&first].profile_id,
            app.custom_agent_panes[&second].profile_id
        );
        tree.remove_node(first).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        assert!(!app.custom_agent_panes.contains_key(&first));
        assert!(app.custom_agent_panes.contains_key(&second));
        apply(
            &mut app,
            ServerEvent::PaneCustomAgentIdentity {
                pane_id: second,
                identity: None,
            },
        );
        assert!(!app.custom_agent_panes.contains_key(&second));
    }

    #[test]
    fn replayed_pane_frozen_event_restores_the_unfreeze_marker() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "frozen Claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        apply(
            &mut app,
            ServerEvent::PaneFrozen {
                pane_id,
                result: Ok(()),
            },
        );

        assert!(app.frozen_panes.contains(&pane_id));
    }

    #[cfg(unix)]
    #[test]
    fn pane_frozen_event_never_waits_for_snapshot_file_io() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let frozen_directory = directory.path().join("frozen-screens");
        std::fs::create_dir_all(&frozen_directory).unwrap();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "frozen Claude", PaneContentKind::Terminal)
            .unwrap();
        let fifo = frozen_directory.join(format!("{}.bin", pane_id.0));
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(0o600)).unwrap();

        let config_directory = directory.path().to_path_buf();
        let (returned_sender, returned_receiver) = std::sync::mpsc::sync_channel(1);
        let event_thread = std::thread::spawn(move || {
            let mut app = app();
            app.config_dir = Some(config_directory);
            apply(&mut app, ServerEvent::TreeSnapshot(tree));
            apply(
                &mut app,
                ServerEvent::PaneFrozen {
                    pane_id,
                    result: Ok(()),
                },
            );
            let _ = returned_sender.send(());
        });
        let returned = returned_receiver
            .recv_timeout(std::time::Duration::from_millis(250))
            .is_ok();
        if !returned {
            let fifo_for_writer = fifo.clone();
            let writer = std::thread::spawn(move || {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(fifo_for_writer)
                    .unwrap();
                drop(file);
            });
            writer.join().unwrap();
        }
        event_thread.join().unwrap();
        assert!(
            returned,
            "PaneFrozen event handling must not wait for disk IO"
        );
    }

    #[test]
    fn live_detected_status_and_why_apply_as_one_event() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        let status = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        let evidence = ilium_ipc::PaneDetectionEvidence {
            observed_at_unix_millis: 1_700_000_000_000,
            stale_after_millis: 30_000,
            applied_status: status.clone(),
            identity: Some(ilium_ipc::DetectionReason {
                rule: "exact codex process".to_string(),
                observed: Some("codex".to_string()),
                context: "current process".to_string(),
            }),
            activity: None,
            goal: None,
        };
        apply(
            &mut app,
            ServerEvent::PaneDetectedStateChanged {
                pane_id,
                status: status.clone(),
                evidence: evidence.clone(),
            },
        );
        assert!(
            matches!(&app.tree.get(pane_id).unwrap().kind, NodeKind::Pane { status: current, .. } if current == &status)
        );
        assert_eq!(
            app.pane_detection_evidence[&pane_id]
                .identity
                .as_ref()
                .unwrap()
                .rule,
            "exact codex process"
        );
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::PlainShell,
            },
        );
        assert!(!app.pane_detection_evidence.contains_key(&pane_id));
        apply(
            &mut app,
            ServerEvent::PaneDetectionEvidenceChanged { pane_id, evidence },
        );
        assert!(!app.pane_detection_evidence.contains_key(&pane_id));
    }

    fn debug_entry(sequence: u64, summary: &str) -> AgentDebugEntry {
        AgentDebugEntry {
            sequence,
            occurred_at_unix_millis: 1_700_000_000_000 + sequence as i64,
            severity: AgentDebugSeverity::Information,
            source: AgentDebugSource::Detector,
            kind: AgentDebugEventKind::DetectionCycle,
            summary: summary.to_string(),
            fields: Vec::new(),
            correlation_id: None,
            context: AgentDebugContext::default(),
            metadata: Default::default(),
        }
    }

    #[test]
    fn tree_snapshot_creates_a_terminal_view_for_a_new_pane() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();

        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        assert!(matches!(
            app.panes.get(&pane_id),
            Some(PaneRuntime::Terminal(_))
        ));
    }

    #[test]
    fn locally_created_terminal_opens_in_the_right_panel_after_confirmation() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));

        app.request_new_terminal(group);
        app.take_outbound_requests();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.active_pane_id(), Some(pane_id));
        assert_eq!(app.focus, crate::app::FocusTarget::Pane);
        assert_eq!(
            app.right_panel_target,
            crate::app::RightPanelTarget::Pane { pane_id }
        );
    }

    #[test]
    fn locally_created_agent_opens_in_the_right_panel_after_confirmation() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));

        app.request_new_command_pane(group, "codex".to_string());
        app.take_outbound_requests();
        let pane_id = tree
            .add_pane(group, "codex", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.active_pane_id(), Some(pane_id));
        assert_eq!(app.focus, crate::app::FocusTarget::Pane);
    }

    #[test]
    fn unrequested_terminal_snapshot_does_not_steal_right_panel_focus() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();

        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.active_pane_id(), None);
        assert_eq!(app.right_panel_target, crate::app::RightPanelTarget::Empty);
        assert!(app.panes.contains_key(&pane_id));
    }

    #[test]
    fn removing_a_pane_forgets_its_server_resize_deduplication_state() {
        let mut app = app();
        app.set_screen_area(Rect::new(0, 0, 140, 40));
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();

        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.focus_pane(pane_id);
        assert!(app.take_outbound_requests().into_iter().any(|request| {
            matches!(
                request,
                ClientRequest::ResizePane {
                    pane_id: resized_pane_id,
                    ..
                } if resized_pane_id == pane_id
            )
        }));

        apply(&mut app, ServerEvent::TreeSnapshot(ilium_core::Tree::new()));
        app.take_outbound_requests();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.focus_pane(pane_id);

        assert!(app.take_outbound_requests().into_iter().any(|request| {
            matches!(
                request,
                ClientRequest::ResizePane {
                    pane_id: resized_pane_id,
                    ..
                } if resized_pane_id == pane_id
            )
        }));
    }

    #[test]
    fn focused_split_member_survives_a_restructure_snapshot() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let project = tree.add_project(std::env::temp_dir()).unwrap();
        let original_group = tree.add_group(project, "original").unwrap();
        let first = tree
            .add_pane(original_group, "first", PaneContentKind::Terminal)
            .unwrap();
        let second = tree
            .add_pane(original_group, "second", PaneContentKind::Terminal)
            .unwrap();
        let outside = tree
            .add_pane(original_group, "outside", PaneContentKind::Terminal)
            .unwrap();
        let split_view = tree
            .create_split_view(
                original_group,
                "User Split",
                SplitOrientation::Vertical,
                &[first, second],
            )
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.focus_pane(second);

        tree.apply_project_restructure(
            project,
            RestructurePlan {
                children: vec![RestructureNode::Group {
                    title: "AI regrouped".to_string(),
                    short_title: None,
                    icon: None,
                    children: vec![
                        RestructureNode::ExistingSplitView {
                            id: split_view,
                            children: vec![
                                RestructureNode::Pane {
                                    id: first,
                                    title: "renamed first".to_string(),
                                    short_title: None,
                                    icon: None,
                                },
                                RestructureNode::Pane {
                                    id: second,
                                    title: "renamed second".to_string(),
                                    short_title: None,
                                    icon: None,
                                },
                            ],
                        },
                        RestructureNode::Pane {
                            id: outside,
                            title: "renamed outside".to_string(),
                            short_title: None,
                            icon: None,
                        },
                    ],
                }],
            },
        )
        .unwrap();
        let regrouped = tree.children_of(project).unwrap()[0];

        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(
            app.right_panel_target,
            crate::app::RightPanelTarget::SplitView {
                split_id: split_view,
                active_pane_id: Some(second),
            }
        );
        assert_eq!(app.displayed_pane_ids(), vec![first, second]);
        assert_eq!(app.selected_node_id(), Some(second));
        assert_eq!(
            app.tree_state.selected(),
            &[project, regrouped, split_view, second]
        );
        assert_eq!(app.focus, crate::app::FocusTarget::Pane);
    }

    #[test]
    fn tree_focused_split_row_survives_a_restructure_snapshot() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let project = tree.add_project(std::env::temp_dir()).unwrap();
        let original_group = tree.add_group(project, "original").unwrap();
        let first = tree
            .add_pane(original_group, "first", PaneContentKind::Terminal)
            .unwrap();
        let second = tree
            .add_pane(original_group, "second", PaneContentKind::Terminal)
            .unwrap();
        let split_view = tree
            .create_split_view(
                original_group,
                "User Split",
                SplitOrientation::Horizontal,
                &[first, second],
            )
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.select_node(split_view);
        app.focus = crate::app::FocusTarget::Tree;
        app.right_panel_target = crate::app::RightPanelTarget::SplitView {
            split_id: split_view,
            active_pane_id: None,
        };

        tree.apply_project_restructure(
            project,
            RestructurePlan {
                children: vec![RestructureNode::Group {
                    title: "AI regrouped".to_string(),
                    short_title: None,
                    icon: None,
                    children: vec![RestructureNode::ExistingSplitView {
                        id: split_view,
                        children: vec![
                            RestructureNode::Pane {
                                id: first,
                                title: "renamed first".to_string(),
                                short_title: None,
                                icon: None,
                            },
                            RestructureNode::Pane {
                                id: second,
                                title: "renamed second".to_string(),
                                short_title: None,
                                icon: None,
                            },
                        ],
                    }],
                }],
            },
        )
        .unwrap();
        let regrouped = tree.children_of(project).unwrap()[0];

        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(split_view));
        assert_eq!(app.tree_state.selected(), &[project, regrouped, split_view]);
        assert_eq!(
            app.right_panel_target,
            crate::app::RightPanelTarget::SplitView {
                split_id: split_view,
                active_pane_id: None,
            }
        );
        assert_eq!(app.displayed_pane_ids(), vec![first, second]);
        assert_eq!(app.focus, crate::app::FocusTarget::Tree);
    }

    #[test]
    fn debug_snapshot_and_live_events_merge_in_sequence_order_without_duplicates() {
        let mut app = app();
        let pane_id = ilium_core::NodeId(7);

        apply(
            &mut app,
            ServerEvent::PaneDebugLogSnapshot {
                pane_id,
                through_sequence: 3,
                retained_from_sequence: 1,
                dropped_entry_count: 0,
                entries: vec![debug_entry(1, "first"), debug_entry(3, "third")],
            },
        );
        apply(
            &mut app,
            ServerEvent::PaneDebugEntryAppended {
                pane_id,
                entry: debug_entry(2, "second"),
            },
        );
        apply(
            &mut app,
            ServerEvent::PaneDebugEntryAppended {
                pane_id,
                entry: debug_entry(3, "third replay copy"),
            },
        );

        let cache = app.agent_debug_logs.get(&pane_id).unwrap();
        assert_eq!(
            cache
                .log
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(cache.log.entries[2].summary, "third replay copy");
        assert_eq!(cache.through_sequence, 3);
        assert!(!cache.is_loading);

        apply(
            &mut app,
            ServerEvent::PaneDebugLogSnapshot {
                pane_id,
                through_sequence: 3,
                retained_from_sequence: 3,
                dropped_entry_count: 2,
                entries: Vec::new(),
            },
        );
        let cache = app.agent_debug_logs.get(&pane_id).unwrap();
        assert_eq!(
            cache
                .log
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(cache.log.dropped_entry_count, 2);
    }

    /// Regression test: the server broadcasts `PaneDebugEntryAppended` to
    /// every connected client for every recorded entry whenever the
    /// agent-debug journal is enabled, whether or not that client ever
    /// opened the debug view for that pane (which is the only path that
    /// sends a `PaneDebugLogSnapshot`). Driving `apply()` with nothing but
    /// live appends -- no snapshot ever received -- past
    /// `MAXIMUM_AGENT_DEBUG_ENTRIES` proves the live-append arm alone keeps
    /// this cache bounded, not just the on-demand replay path.
    #[test]
    fn live_appends_alone_stay_within_the_retention_cap_without_a_snapshot() {
        let mut app = app();
        let pane_id = ilium_core::NodeId(7);

        for sequence in 1..=(ilium_agent_debug::MAXIMUM_AGENT_DEBUG_ENTRIES as u64 + 25) {
            apply(
                &mut app,
                ServerEvent::PaneDebugEntryAppended {
                    pane_id,
                    entry: debug_entry(sequence, &format!("event {sequence}")),
                },
            );
        }

        let cache = app.agent_debug_logs.get(&pane_id).unwrap();
        assert_eq!(
            cache.log.entries.len(),
            ilium_agent_debug::MAXIMUM_AGENT_DEBUG_ENTRIES
        );
        assert_eq!(cache.log.dropped_entry_count, 25);
        assert!(cache.log.retained_from_sequence() > 1);
    }

    #[test]
    fn closing_a_pane_closes_its_nested_debug_save_flow_and_cache() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.agent_debug_logs.insert(pane_id, Default::default());
        app.modal_stack.push(crate::app::Mode::AgentDebugLog(
            crate::app::AgentDebugLogViewState {
                pane_id,
                scroll_position: crate::app::AgentDebugLogScrollPosition::FromNewest(0),
            },
        ));
        app.mode = crate::app::Mode::AgentDebugSavePath(
            pane_id,
            crate::text_prompt::TextPromptState::new("/tmp/agent.log"),
        );

        apply(&mut app, ServerEvent::TreeSnapshot(ilium_core::Tree::new()));

        assert!(matches!(app.mode, crate::app::Mode::Normal));
        assert!(app.modal_stack.is_empty());
        assert!(!app.agent_debug_logs.contains_key(&pane_id));
    }

    #[test]
    fn type_order_hit_testing_rebuilds_when_a_shell_becomes_an_agent() {
        let mut app = app();
        app.set_screen_area(Rect::new(0, 0, 100, 30));
        app.ui_settings.tree_order = crate::config::TreeOrder::Type;
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let shell = tree
            .add_pane(group, "a-shell", PaneContentKind::Terminal)
            .unwrap();
        let agent = tree
            .add_pane(group, "z-agent", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.tree_state.open(vec![group]);
        let list = crate::tree_ui::list_area(app.layout.tree_area);

        assert_eq!(
            app.tree_node_at(Position::new(list.x, list.y + 1))
                .map(|hit| hit.id),
            Some(shell)
        );

        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id: agent,
                status: PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None),
            },
        );

        assert_eq!(
            app.tree_node_at(Position::new(list.x, list.y + 1))
                .map(|hit| hit.id),
            Some(agent)
        );
    }

    #[test]
    fn detection_and_prompt_updates_resize_when_prompt_appears() {
        // Regression test: the toolbar must not depend on a full
        // `TreeSnapshot` following detection -- the server's actual
        // detection path broadcasts an incremental `PaneStatusChanged`
        // (`ilium-server::detection`), never a snapshot, so latching only
        // inside `apply_tree_snapshot` left the toolbar permanently dark for
        // every pane whose agent was detected after creation (the common
        // case: a user types `codex` into an already-open shell pane).
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.panes.insert(
            pane_id,
            PaneRuntime::Terminal(Box::new(TerminalView::new(24, 80))),
        );
        app.right_panel_target = crate::app::RightPanelTarget::Pane { pane_id };
        app.set_screen_area(Rect::new(0, 0, 120, 40));
        let before = app.pane_viewport(pane_id).unwrap();
        assert!(before.toolbar_area.is_some());
        app.take_outbound_requests(); // drop the initial-size ResizePane

        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None),
            },
        );

        assert!(app.agent_toolbar_latched_panes.contains(&pane_id));
        assert!(app.shows_agent_toolbar(pane_id));
        let after = app.pane_viewport(pane_id).unwrap();
        assert!(after.toolbar_area.is_some());
        assert!(!app.shows_last_prompt_banner(pane_id));
        assert_eq!(after, before);
        assert!(app.take_outbound_requests().is_empty());

        apply(
            &mut app,
            ServerEvent::PaneLastPromptChanged {
                pane_id,
                last_prompt: Some("say hello".to_string()),
            },
        );
        assert!(app.shows_last_prompt_banner(pane_id));
        let with_prompt = app.pane_viewport(pane_id).unwrap();
        assert!(with_prompt.content_area.height < before.content_area.height);
        assert_eq!(
            with_prompt.last_prompt_area.unwrap().height,
            u16::from(app.ui_settings.last_prompt_max_lines)
        );
        assert!(app
            .take_outbound_requests()
            .iter()
            .any(|request| matches!(request, ClientRequest::ResizePane { .. })));
    }

    #[test]
    fn a_wrapped_prompt_uses_the_fixed_budget_after_resizing() {
        // Regression test for the banner growing past one row without ever
        // reserving its full `max_lines` ceiling: a prompt long enough to
        // wrap, but not long enough to hit the default four-line cap.
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.panes.insert(
            pane_id,
            PaneRuntime::Terminal(Box::new(TerminalView::new(24, 80))),
        );
        app.right_panel_target = crate::app::RightPanelTarget::Pane { pane_id };
        app.set_screen_area(Rect::new(0, 0, 120, 40));
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None),
            },
        );
        let after_toolbar = app.pane_viewport(pane_id).unwrap();
        let width = after_toolbar.content_area.width;
        app.take_outbound_requests();

        // The exact row count this specific text needs at this specific
        // width is computed with the same wrap function the banner itself
        // uses -- already covered byte-for-byte by `last_prompt_banner`'s
        // own unit tests -- so this test is free to assert the *wiring*
        // (viewport reservation and PTY resize actually agreeing with that
        // count) without hand-deriving wrap arithmetic from a hardcoded
        // width that could silently drift from the real layout.
        let text: String = (0..40)
            .map(|index| format!("word{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let expected_rows = crate::last_prompt_banner::wrap_lines(&text, width).len();
        assert!(
            expected_rows > 1,
            "test text must actually need wrapping at width {width}"
        );
        assert!(
            expected_rows <= 4,
            "keep this test inside the default max-lines ceiling, got {expected_rows} rows"
        );

        apply(
            &mut app,
            ServerEvent::PaneLastPromptChanged {
                pane_id,
                last_prompt: Some(text),
            },
        );
        let with_prompt = app.pane_viewport(pane_id).unwrap();
        assert!(with_prompt.content_area.height < after_toolbar.content_area.height);
        assert_eq!(
            with_prompt.last_prompt_area.unwrap().height,
            u16::from(app.ui_settings.last_prompt_max_lines)
        );
        assert!(app
            .take_outbound_requests()
            .iter()
            .any(|request| matches!(request, ClientRequest::ResizePane { .. })));
    }

    #[test]
    fn tree_snapshot_drops_runtimes_for_removed_panes() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        assert!(app.panes.contains_key(&pane_id));

        tree.remove_node(pane_id).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert!(!app.panes.contains_key(&pane_id));
    }

    #[test]
    fn removing_the_selected_pane_focuses_the_next_visible_pane_below_it() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        tree.add_pane(group, "first", PaneContentKind::Terminal)
            .unwrap();
        let selected = tree
            .add_pane(group, "selected", PaneContentKind::Terminal)
            .unwrap();
        let next = tree
            .add_pane(group, "next", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![group]);
        app.focus_pane(selected);

        tree.remove_node(selected).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(next));
        assert_eq!(app.active_pane_id(), Some(next));
        assert_eq!(app.focus, crate::app::FocusTarget::Pane);
    }

    #[test]
    fn selected_pane_path_is_rebuilt_after_the_pane_moves_to_another_group() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let source_group = tree.add_group(ROOT_ID, "source").unwrap();
        let destination_group = tree.add_group(ROOT_ID, "destination").unwrap();
        let pane_id = tree
            .add_pane(source_group, "selected", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.focus_pane(pane_id);
        assert_eq!(app.tree_state.selected(), &[source_group, pane_id]);

        tree.move_node(pane_id, destination_group, None).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(pane_id));
        assert_eq!(app.tree_state.selected(), &[destination_group, pane_id]);
        assert!(app.tree_state.opened().contains(&vec![destination_group]));
        assert_eq!(app.active_pane_id(), Some(pane_id));
    }

    #[test]
    fn removing_a_container_skips_its_removed_descendants_for_the_next_row() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let removed_group = tree.add_group(ROOT_ID, "remove me").unwrap();
        tree.add_pane(removed_group, "child", PaneContentKind::Terminal)
            .unwrap();
        let next_group = tree.add_group(ROOT_ID, "next group").unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![removed_group]);
        app.select_node(removed_group);
        app.focus = crate::app::FocusTarget::Tree;

        tree.remove_node(removed_group).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(next_group));
        assert_eq!(app.active_pane_id(), None);
        assert_eq!(app.focus, crate::app::FocusTarget::Tree);
    }

    #[test]
    fn removed_selection_successor_follows_the_configured_sidebar_order() {
        let mut app = app();
        app.ui_settings.tree_order = crate::config::TreeOrder::NameAscending;
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let beta = tree
            .add_pane(group, "beta", PaneContentKind::Terminal)
            .unwrap();
        tree.add_pane(group, "zulu", PaneContentKind::Terminal)
            .unwrap();
        let alpha = tree
            .add_pane(group, "alpha", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![group]);
        app.focus_pane(alpha);

        tree.remove_node(alpha).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(beta));
        assert_eq!(app.active_pane_id(), Some(beta));
    }

    #[test]
    fn removing_the_last_visible_row_falls_back_to_the_previous_row() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let previous = tree
            .add_pane(group, "previous", PaneContentKind::Terminal)
            .unwrap();
        let selected = tree
            .add_pane(group, "selected", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![group]);
        app.focus_pane(selected);

        tree.remove_node(selected).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(previous));
        assert_eq!(app.active_pane_id(), Some(previous));
    }

    #[test]
    fn removing_an_active_split_member_activates_the_next_split_member() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let selected = tree
            .add_pane(group, "selected", PaneContentKind::Terminal)
            .unwrap();
        let next = tree
            .add_pane(group, "next", PaneContentKind::Terminal)
            .unwrap();
        let split = tree
            .create_split_view(
                group,
                "split",
                ilium_core::SplitOrientation::Vertical,
                &[selected, next],
            )
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![group]);
        app.tree_state.open(vec![group, split]);
        app.focus_pane(selected);

        tree.remove_node(selected).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), Some(next));
        assert_eq!(app.active_pane_id(), Some(next));
        assert_eq!(app.displayed_pane_ids(), vec![next]);
    }

    #[test]
    fn removing_the_only_visible_subtree_clears_selection_and_the_right_panel() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "only group").unwrap();
        let pane = tree
            .add_pane(group, "only pane", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));
        app.tree_state.open(vec![group]);
        app.focus_pane(pane);
        app.select_node(group);

        tree.remove_node(group).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(app.selected_node_id(), None);
        assert_eq!(app.active_pane_id(), None);
        assert_eq!(app.focus, crate::app::FocusTarget::Tree);
    }

    #[test]
    fn new_board_snapshot_loads_an_existing_markdown_file_without_overwriting_it() {
        let path = std::env::temp_dir().join(format!(
            "ilium-existing-board-{}-{}.md",
            std::process::id(),
            crate::scheduled_input::unix_millis_now()
        ));
        let original = "# General\n\n* [ ] Existing task\n";
        std::fs::write(&path, original).unwrap();

        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let board_id = tree
            .add_board(
                group,
                "General".to_string(),
                ilium_core::BoardStorage::MarkdownFile { path: path.clone() },
            )
            .unwrap();

        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        app.settle_filesystem_for_test();
        let Some(PaneRuntime::Board(board)) = app.panes.get(&board_id) else {
            panic!("existing Markdown storage should hydrate a board runtime");
        };
        assert_eq!(board.columns[0].title, "General");
        assert_eq!(board.columns[0].cards[0].title, "[ ] Existing task");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let _ = std::fs::remove_file(path);
    }

    /// Regression test: `NodeId` is never reused (see `ilium_core::Tree`),
    /// so every pane-keyed cache here that isn't pruned alongside
    /// `app.panes` accumulates one stale entry per pane ever created for
    /// the life of the client process -- a real, if slow, memory leak
    /// across long-running sessions with heavy pane churn.
    #[test]
    fn weekly_ownership_begins_at_verified_binding_and_ends_on_clear() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session".into(),
                process_id: Some(123),
                process_identity_inode: Some(456),
                title_generation: 0,
                transcript_path: None,
            },
        );
        assert!(app
            .agent_binding_observed_at_ms
            .get(&pane_id)
            .is_some_and(|at| *at > 0));
        apply(
            &mut app,
            ServerEvent::PaneSessionIdCleared {
                pane_id,
                title_generation: 1,
            },
        );
        assert!(!app.agent_binding_observed_at_ms.contains_key(&pane_id));
    }

    #[test]
    fn weekly_ownership_requires_a_new_binding_after_agent_status_is_lost() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        let agent_status =
            PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        tree.set_pane_status(pane_id, agent_status.clone()).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        let resolution = || ServerEvent::PaneSessionIdResolved {
            pane_id,
            session_id: "session".into(),
            process_id: Some(123),
            process_identity_inode: Some(456),
            title_generation: 0,
            transcript_path: None,
        };
        apply(&mut app, resolution());
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::PlainShell,
            },
        );
        assert!(!app.agent_binding_observed_at_ms.contains_key(&pane_id));
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: agent_status.clone(),
            },
        );
        assert!(!app.agent_binding_observed_at_ms.contains_key(&pane_id));
        apply(&mut app, resolution());
        assert!(app.agent_binding_observed_at_ms.contains_key(&pane_id));

        let mut replacement = app.tree.clone();
        replacement
            .set_pane_status(pane_id, PaneStatus::PlainShell)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(replacement));
        assert!(!app.agent_binding_observed_at_ms.contains_key(&pane_id));
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: agent_status,
            },
        );
        assert!(!app.agent_binding_observed_at_ms.contains_key(&pane_id));
    }

    #[test]
    fn tree_snapshot_prunes_pane_keyed_caches_for_removed_panes() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree.clone()));

        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(12345),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );
        app.title_inference_attempts
            .insert((pane_id, "session-1".to_string()), 1);
        app.inferred_title_session_ids
            .insert(pane_id, "session-1".to_string());
        app.enter_press_counts.insert(pane_id, 3);
        app.terminal_retitle_content_hashes.insert(pane_id, 42);
        app.titles_loading.insert(pane_id);
        app.restored_editor_paths
            .insert(pane_id, std::path::PathBuf::from("/tmp/does-not-matter.md"));
        assert!(app.agent_session_ids.contains_key(&pane_id));
        assert_eq!(app.agent_process_ids.get(&pane_id), Some(&12345));
        assert!(app
            .title_inference_attempts
            .contains_key(&(pane_id, "session-1".to_string())));
        assert!(app.inferred_title_session_ids.contains_key(&pane_id));
        assert!(app.enter_press_counts.contains_key(&pane_id));
        assert!(app.terminal_retitle_content_hashes.contains_key(&pane_id));
        assert!(app.titles_loading.contains(&pane_id));
        assert!(app.restored_editor_paths.contains_key(&pane_id));

        tree.remove_node(pane_id).unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert!(!app.agent_session_ids.contains_key(&pane_id));
        assert!(!app.agent_process_ids.contains_key(&pane_id));
        assert!(!app
            .title_inference_attempts
            .contains_key(&(pane_id, "session-1".to_string())));
        assert!(!app.inferred_title_session_ids.contains_key(&pane_id));
        assert!(!app.enter_press_counts.contains_key(&pane_id));
        assert!(!app.terminal_retitle_content_hashes.contains_key(&pane_id));
        assert!(!app.titles_loading.contains(&pane_id));
        assert!(!app.restored_editor_paths.contains_key(&pane_id));
    }

    /// Regression test: `title_inference_attempts` is keyed by `(pane_id,
    /// session_id)`, so a `/resume` that changes a still-live pane's session
    /// id is invisible to `apply_tree_snapshot`'s `live_pane_ids`-based
    /// pruning -- that pane never leaves the tree. Without pruning the
    /// previous session's entry at the point the session id changes, each
    /// resume of the same pane would leave one more stale attempt-counter
    /// entry behind for the life of the client process.
    #[test]
    fn session_id_change_prunes_the_previous_sessions_attempt_counter() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(12345),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );
        app.title_inference_attempts
            .insert((pane_id, "session-1".to_string()), 1);
        app.record_last_prompt(pane_id, Some("previous session prompt"));

        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-2".to_string(),
                process_id: Some(23456),
                process_identity_inode: None,
                title_generation: 1,
                transcript_path: None,
            },
        );

        assert!(!app
            .title_inference_attempts
            .contains_key(&(pane_id, "session-1".to_string())));
        assert!(!app.last_prompt_history.contains_key(&pane_id));
    }

    #[test]
    fn process_refresh_for_the_same_session_updates_metadata_without_retriggering() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        tree.set_pane_status(
            pane_id,
            PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
        )
        .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        let first_occurrence = apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(12345),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );
        assert_eq!(
            first_occurrence,
            Some(TriggerOccurrence::for_pane(
                TriggerEvent::AgentSessionReady,
                pane_id,
            ))
        );

        app.title_inference_attempts
            .insert((pane_id, "session-1".to_string()), 2);
        let refresh_occurrence = apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(23456),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );

        assert_eq!(refresh_occurrence, None);
        assert_eq!(app.agent_process_ids.get(&pane_id), Some(&23456));
        assert_eq!(
            app.title_inference_attempts
                .get(&(pane_id, "session-1".to_string())),
            Some(&2)
        );
    }

    #[test]
    fn renewed_session_resolution_discards_previous_codex_goal_observation() {
        use crate::session_goal_store::CodexContext;
        use ilium_agent_session::goal_evidence::GoalPhase;
        use std::collections::BTreeMap;
        use std::time::Instant;

        let mut app = app();
        let pane_id = NodeId(7);
        let context = CodexContext {
            session_id: "synthetic-thread".into(),
            project: "/project".into(),
            home: "/home".into(),
            transcript_path: Some("/home/.codex/sessions/transcript.jsonl".into()),
            process_id: 42,
            process_identity_inode: 123,
            identity_generation: 1,
            screen: Some(GoalPhase::Active),
        };
        let resolution = || ServerEvent::PaneSessionIdResolved {
            pane_id,
            session_id: context.session_id.clone(),
            process_id: Some(context.process_id),
            process_identity_inode: Some(context.process_identity_inode),
            title_generation: context.identity_generation,
            transcript_path: context.transcript_path.clone(),
        };
        apply(&mut app, resolution());
        assert_eq!(
            app.agent_process_identity_inode.get(&pane_id),
            Some(&context.process_identity_inode)
        );
        app.session_goals
            .tick(BTreeMap::from([(pane_id, context.clone())]), Instant::now());
        assert!(app.session_goals.observation(pane_id, &context).is_some());

        // A replacement process can reuse both the numeric ID and transcript.
        apply(&mut app, resolution());
        assert!(app.session_goals.observation(pane_id, &context).is_none());
    }

    #[test]
    fn renewed_session_resolution_discards_previous_claude_goal_observation() {
        use crate::session_goal_claude::ClaudeContext;
        use crate::session_stats_store::StatsRequest;
        use ilium_agent_session::goal_evidence::GoalPhase;
        use std::collections::BTreeMap;
        use std::time::Instant;

        let mut app = app();
        let pane_id = NodeId(8);
        let context = ClaudeContext {
            request: StatsRequest {
                transcript_hint: None,
                class: AgentClass::Claude,
                session_id: "synthetic-session".into(),
                project_path: "/project".into(),
                home: "/home".into(),
            },
            process_id: 42,
            process_identity_inode: 123,
            transcript_path: "/home/.claude/projects/synthetic.jsonl".into(),
            identity_generation: 1,
            screen: Some(GoalPhase::Active),
        };
        let resolution = || ServerEvent::PaneSessionIdResolved {
            pane_id,
            session_id: context.request.session_id.clone(),
            process_id: Some(context.process_id),
            process_identity_inode: Some(context.process_identity_inode),
            title_generation: context.identity_generation,
            transcript_path: Some(context.transcript_path.clone()),
        };
        apply(&mut app, resolution());
        assert_eq!(
            app.agent_process_identity_inode.get(&pane_id),
            Some(&context.process_identity_inode)
        );
        app.claude_goals
            .tick(BTreeMap::from([(pane_id, context.clone())]), Instant::now());
        assert!(app.claude_goals.observation(pane_id, &context).is_some());

        apply(&mut app, resolution());
        assert!(app.claude_goals.observation(pane_id, &context).is_none());
    }

    #[test]
    fn session_id_clear_removes_every_title_inference_guard() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(12345),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );
        app.title_inference_attempts
            .insert((pane_id, "session-1".to_string()), 2);
        app.inferred_title_session_ids
            .insert(pane_id, "session-1".to_string());
        app.titles_loading.insert(pane_id);
        app.frozen_panes.insert(pane_id);
        app.record_last_prompt(pane_id, Some("previous session prompt"));

        apply(
            &mut app,
            ServerEvent::PaneSessionIdCleared {
                pane_id,
                title_generation: 1,
            },
        );

        assert!(!app.agent_session_ids.contains_key(&pane_id));
        assert!(!app.agent_process_ids.contains_key(&pane_id));
        assert!(!app
            .title_inference_attempts
            .contains_key(&(pane_id, "session-1".to_string())));
        assert!(!app.inferred_title_session_ids.contains_key(&pane_id));
        assert!(!app.titles_loading.contains(&pane_id));
        assert!(!app.last_prompt_history.contains_key(&pane_id));
        assert!(app.frozen_panes.contains(&pane_id));
    }

    #[test]
    fn fresh_conversation_clear_keeps_the_session_but_drops_its_title_guards() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        apply(
            &mut app,
            ServerEvent::PaneSessionIdResolved {
                pane_id,
                session_id: "session-1".to_string(),
                process_id: Some(12345),
                process_identity_inode: None,
                title_generation: 0,
                transcript_path: None,
            },
        );
        app.title_inference_attempts
            .insert((pane_id, "session-1".to_string()), 2);
        app.inferred_title_session_ids
            .insert(pane_id, "session-1".to_string());
        app.titles_loading.insert(pane_id);

        apply(
            &mut app,
            ServerEvent::PaneSessionTitleCleared {
                pane_id,
                title_generation: 1,
            },
        );

        assert_eq!(
            app.agent_session_ids.get(&pane_id),
            Some(&"session-1".to_string())
        );
        assert_eq!(app.agent_title_generations.get(&pane_id), Some(&1));
        assert!(!app
            .title_inference_attempts
            .contains_key(&(pane_id, "session-1".to_string())));
        assert!(!app.inferred_title_session_ids.contains_key(&pane_id));
        assert!(!app.titles_loading.contains(&pane_id));
    }

    #[test]
    fn screen_update_feeds_the_matching_terminal_view() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        apply(
            &mut app,
            ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 1,
                sequence: 1,
                bytes: b"hello".to_vec(),
            },
        );

        let Some(PaneRuntime::Terminal(view)) = app.panes.get(&pane_id) else {
            panic!("expected a terminal view");
        };
        assert!(view
            .with_screen(|screen| screen.contents())
            .contains("hello"));
        assert_eq!(
            app.terminal_activity
                .phase(pane_id, app.started_at.elapsed().as_millis()),
            Some(TerminalActivityPhase::Fast)
        );
    }

    #[test]
    fn attach_replay_does_not_mark_a_plain_terminal_active() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        apply(
            &mut app,
            ServerEvent::TerminalReplay {
                pane_id,
                through_sequence: 1,
                bytes: b"restored output".to_vec(),
                is_complete: true,
            },
        );

        assert!(!app
            .terminal_activity
            .has_visible_activity(app.started_at.elapsed().as_millis()));
    }

    #[test]
    fn known_agent_output_skips_activity_and_plain_transition_resynchronizes() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "terminal", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::from_activity(
                    ilium_core::AgentClass::Codex,
                    ilium_core::AgentActivity::Working,
                    None,
                ),
            },
        );
        apply(
            &mut app,
            ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 1,
                sequence: 1,
                bytes: b"agent output".to_vec(),
            },
        );

        assert!(!app
            .terminal_activity
            .has_visible_activity(app.started_at.elapsed().as_millis()));

        apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::PlainShell,
            },
        );
        apply(
            &mut app,
            ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 2,
                sequence: 2,
                bytes: b"\x1b[33m".to_vec(),
            },
        );

        assert!(!app
            .terminal_activity
            .has_visible_activity(app.started_at.elapsed().as_millis()));

        apply(
            &mut app,
            ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 3,
                sequence: 3,
                bytes: b"\rplain output".to_vec(),
            },
        );

        assert_eq!(
            app.terminal_activity
                .phase(pane_id, app.started_at.elapsed().as_millis()),
            Some(TerminalActivityPhase::Fast)
        );
    }

    #[test]
    fn pane_status_changed_updates_the_tree() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "claude", PaneContentKind::Terminal)
            .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));
        app.agent_session_ids
            .insert(pane_id, "session-ready".to_owned());

        let applied = apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: ilium_core::PaneStatus::from_activity(
                    ilium_core::AgentClass::Claude,
                    ilium_core::AgentActivity::Working,
                    None,
                ),
            },
        );

        assert_eq!(
            applied,
            Some(TriggerOccurrence::for_pane(
                TriggerEvent::AgentSessionReady,
                pane_id,
            ))
        );

        match &app.tree.get(pane_id).unwrap().kind {
            NodeKind::Pane { status, .. } => assert_eq!(
                *status,
                ilium_core::PaneStatus::from_activity(
                    ilium_core::AgentClass::Claude,
                    ilium_core::AgentActivity::Working,
                    None
                )
            ),
            _ => panic!("expected a pane"),
        }
    }

    #[test]
    fn agent_finished_trigger_uses_the_sound_transition_classifier() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "codex", PaneContentKind::Terminal)
            .unwrap();
        tree.set_pane_status(
            pane_id,
            PaneStatus::from_activity(AgentClass::Codex, AgentActivity::WaitingBackground, None),
        )
        .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        let finished = apply(
            &mut app,
            ServerEvent::PaneStatusChanged {
                pane_id,
                status: PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
            },
        );

        assert_eq!(
            finished,
            Some(TriggerOccurrence::for_pane(
                TriggerEvent::AgentFinishedWork,
                pane_id,
            ))
        );
        assert_eq!(
            ilium_sound::event_for_transition(
                Some(&PaneStatus::from_activity(
                    AgentClass::Codex,
                    AgentActivity::WaitingBackground,
                    None
                )),
                &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
            ),
            Some(ilium_sound::SoundEvent::AgentFinished)
        );
        // Busy -> Idle is the server's parked-on-a-monitor outcome, never a
        // finished turn.
        assert_eq!(
            ilium_sound::event_for_transition(
                Some(&PaneStatus::from_activity(
                    AgentClass::Codex,
                    AgentActivity::Working,
                    None
                )),
                &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None),
            ),
            None
        );
    }

    #[test]
    fn prompt_events_distinguish_agent_submissions_from_terminal_cadence() {
        let mut app = app();
        let mut tree = ilium_core::Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let shell_id = tree
            .add_pane(group, "shell", PaneContentKind::Terminal)
            .unwrap();
        let agent_id = tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        tree.set_pane_status(
            agent_id,
            PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
        )
        .unwrap();
        apply(&mut app, ServerEvent::TreeSnapshot(tree));

        assert_eq!(
            apply(
                &mut app,
                ServerEvent::PanePromptSubmitted {
                    pane_id: shell_id,
                    source: PromptSubmissionSource::Keyboard,
                },
            ),
            None
        );
        assert_eq!(
            apply(
                &mut app,
                ServerEvent::PanePromptSubmitted {
                    pane_id: shell_id,
                    source: PromptSubmissionSource::ScheduledInput,
                },
            ),
            Some(TriggerOccurrence::for_pane(
                TriggerEvent::TerminalActivityCheckpoint,
                shell_id,
            ))
        );
        assert_eq!(
            apply(
                &mut app,
                ServerEvent::PanePromptSubmitted {
                    pane_id: agent_id,
                    source: PromptSubmissionSource::QueuedPrompt,
                },
            ),
            Some(TriggerOccurrence::for_pane(
                TriggerEvent::AgentPromptSubmitted,
                agent_id,
            ))
        );
    }

    #[test]
    fn initial_state_complete_is_the_global_startup_trigger() {
        let mut app = app();
        app.agent_setup_settings.never_ask_global = true;
        assert_eq!(
            apply(&mut app, ServerEvent::InitialStateSyncComplete),
            Some(TriggerOccurrence::global(TriggerEvent::StartupComplete))
        );
    }

    #[test]
    fn automatic_setup_runs_at_initial_sync_without_displacing_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let chatroom_file = directory.path().join("global-chatroom.md");
        std::fs::write(&chatroom_file, "# Keep\n").unwrap();
        crate::agent_feature_setup::install(
            &chatroom_file,
            crate::agent_feature_setup::AgentFeature::Chatroom,
        )
        .unwrap();
        let mut app = App::new("test".to_string(), directory.path().to_path_buf());
        app.apply_agent_setup_settings(crate::config::AgentSetupSettings {
            chatroom_global_file: Some(directory.path().join("global-chatroom.md")),
            progress_global_file: Some(directory.path().join("global-progress.md")),
            ..crate::config::AgentSetupSettings::default()
        });

        app.maybe_show_agent_setup_prompt();
        assert!(matches!(app.mode, crate::app::Mode::Normal));
        apply(
            &mut app,
            ServerEvent::SessionRecoveryAvailable { pane_count: 2 },
        );
        apply(&mut app, ServerEvent::InitialStateSyncComplete);
        app.settle_filesystem_for_test();
        assert!(matches!(
            app.mode,
            crate::app::Mode::ConfirmSessionRecovery { pane_count: 2 }
        ));
        assert_eq!(std::fs::read_to_string(&chatroom_file).unwrap(), "# Keep\n");
        assert_eq!(
            crate::agent_feature_setup::status(
                &directory.path().join("global-progress.md"),
                crate::agent_feature_setup::AgentFeature::Progress,
            )
            .unwrap(),
            crate::agent_feature_setup::FeatureSetupStatus::Managed
        );

        app.mode = crate::app::Mode::Normal;
        app.maybe_show_agent_setup_prompt();
        assert!(matches!(app.mode, crate::app::Mode::Normal));
    }
}
