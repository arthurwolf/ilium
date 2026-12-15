//! IPC layer: accepts connections on the session's endpoint and drives each one
//! (see [`connection`]), dispatching requests through [`handlers`].

mod connection;
pub(crate) use connection::SERVER_EVENT_RETIREMENT_BYTES;
pub(crate) mod direct_events;
pub(crate) use direct_events::DirectEventSender;
pub(crate) use direct_events::EventReply;
mod evidence_refresh;
pub(crate) use evidence_refresh::EvidenceRefreshGate;
// `pub(crate)`, not private: `crate::run`'s crash-recovery restore path
// (in `lib.rs`) calls `handlers::spawn_and_register_pane` directly, the
// same function `handle_new_pane` uses for a live client's `NewPane`
// request -- see that function's doc comment for why the two share it.
pub(crate) mod handlers;
mod recaps;
mod traffic;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use ilium_transport::{is_transient_accept_error, SessionListener};

use crate::state::ServerState;

/// Maximum number of accepted IPC streams owned by one session. This is a
/// socket/task bound, independent of the execution bank's client/job quotas.
/// Leave room for several interactive attaches and short-lived CLI commands;
/// a peer that occupies a slot indefinitely can still delay later clients.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Accepts connections on `listener` forever, spawning at most
/// `MAX_CONCURRENT_CONNECTIONS` tracked tasks. Capacity is acquired before
/// `accept`, so a saturated session leaves additional peers in the transport
/// backlog (Unix) or waiting for a named-pipe instance (Windows); it never
/// accepts a stream and then discards its already-sent bytes. A transient
/// per-attempt accept failure is retried. Other failures end the loop so
/// `run` can shut down the session.
pub async fn accept_loop(state: Arc<ServerState>, listener: SessionListener) {
    accept_loop_with_limit(state, listener, MAX_CONCURRENT_CONNECTIONS).await;
}

async fn accept_loop_with_limit(
    state: Arc<ServerState>,
    mut listener: SessionListener,
    connection_limit: usize,
) {
    if connection_limit == 0 {
        tracing::error!("IPC connection limit must be positive");
        return;
    }

    loop {
        wait_for_connection_slot(&state, connection_limit).await;
        let stream = match listener.accept().await {
            Ok(accepted) => accepted,
            // A peer that aborts/resets its connection mid-handshake (or an
            // interrupted syscall) is a per-connection blip, not a problem
            // with the listener itself -- retry accepting. Anything else
            // (e.g. EMFILE/ENFILE from fd exhaustion, or the listener socket
            // going away) is unrecoverable: looping on it would busy-spin
            // forever instead of honoring this function's documented
            // contract of returning so `run`'s top-level select! can shut
            // the session down.
            Err(error) if is_transient_accept_error(&error) => {
                tracing::warn!("transient error accepting a connection, retrying: {error}");
                continue;
            }
            Err(error) => {
                tracing::error!(
                    "failed to accept a connection, listener is no longer usable: {error}"
                );
                return;
            }
        };

        let connection_state = Arc::clone(&state);
        tracing::info!(session_name = %state.session_name, "client connection accepted");
        let handle = tokio::spawn(async move {
            connection::handle_session(connection_state, stream).await;
        });
        state.track_connection_task(handle);
    }
}

/// A `JoinHandle` is the existing shutdown owner of a connection task. Poll
/// those handles when the registry reaches its limit; Tokio wakes this future
/// when any task completes. Removing a completed handle before the next
/// `accept` keeps both live owners and retained/retiring handles within the
/// same finite limit, including the interval after a task drops its stream but
/// before its JoinHandle reports completion. No polling timer or second task
/// per connection is needed.
async fn wait_for_connection_slot(state: &ServerState, connection_limit: usize) {
    let mut reported_saturation = false;
    std::future::poll_fn(|context| {
        // Match the registry's insertion contract: poisoning means a prior
        // in-memory registry operation panicked, which is unrecoverable here.
        let mut tasks = state.connection_tasks.lock().unwrap();
        let mut index = 0;
        while index < tasks.len() {
            // Poll even a handle that already reports `is_finished()`: that
            // observation cannot reveal whether its task panicked or was
            // cancelled. Only one poll may consume the original JoinError.
            match Pin::new(&mut tasks[index]).poll(context) {
                Poll::Ready(result) => {
                    if let Err(error) = result {
                        tracing::warn!(session_name = %state.session_name, %error, "IPC connection task ended abnormally");
                    }
                    drop(tasks.swap_remove(index));
                }
                Poll::Pending => index += 1,
            }
        }

        if tasks.len() < connection_limit {
            if reported_saturation {
                tracing::info!(
                    session_name = %state.session_name,
                    tracked_connections = tasks.len(),
                    connection_limit,
                    "IPC connection capacity resumed"
                );
            }
            Poll::Ready(())
        } else {
            if !reported_saturation {
                tracing::warn!(
                    session_name = %state.session_name,
                    tracked_connections = tasks.len(),
                    connection_limit,
                    "IPC connection limit reached; waiting before accepting another stream"
                );
                reported_saturation = true;
            }
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ilium_core::NodeId;
    use ilium_ipc::{read_frame, write_frame, ClientRequest, ServerEvent};
    use ilium_transport::{SessionEndpoint, SessionStream};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::config::{DetectionConfig, NotificationsConfig};
    use crate::state::ServerStateOptions;

    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    struct TestListener {
        _directory: tempfile::TempDir,
        endpoint: SessionEndpoint,
        state: Arc<ServerState>,
        accept_task: JoinHandle<()>,
        sound_task: JoinHandle<()>,
    }

    impl TestListener {
        async fn start(connection_limit: usize) -> Self {
            // The isolated runner supplies a short temporary directory for
            // socket identities; transport owns platform-specific handling.
            let parent = std::env::temp_dir();
            let directory = tempfile::Builder::new()
                .prefix("ia")
                .tempdir_in(parent)
                .expect("short temporary socket directory");
            let socket_path = directory.path().join("admission.sock");
            let endpoint = SessionEndpoint::from_path(&socket_path);
            let listener = endpoint.bind().await.expect("bind test endpoint");
            let (sound_requests, sound_task) = crate::sounds::spawn(
                Arc::new(crate::NoopSoundPlayer),
                crate::execution::test_general_client(),
            );
            let state = Arc::new(ServerState::new(ServerStateOptions {
                session_name: "admission-test".to_string(),
                session_cwd: directory.path().to_path_buf(),
                home_dir: directory.path().to_path_buf(),
                snapshot_path: directory.path().join("snapshot.json"),
                socket_path,
                detection_config: DetectionConfig::default(),
                notifications_config: NotificationsConfig::default(),
                sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
                sound_requests,
                custom_signatures: Vec::new(),
                agent_debug_menu_enabled: false,
                progress_monitor_enabled: true,
            }));
            // Production starts the execution bank and ordered journal before
            // the accept loop. Without them `connection::handle` rejects each
            // accepted stream before the registry behavior is exercised.
            let execution = crate::execution::ServerExecution::start()
                .expect("isolated listener execution bank");
            let journal_quota = execution.quota_group();
            assert!(state.execution.set(execution).is_ok());
            assert!(state.events.initialize_journal(journal_quota));
            let loop_state = Arc::clone(&state);
            // Mirrors `run`'s outer shutdown select: a saturated accept loop
            // must remain cancellable even though it does not call accept.
            let accept_task = tokio::spawn(async move {
                tokio::select! {
                    () = accept_loop_with_limit(Arc::clone(&loop_state), listener, connection_limit) => {}
                    () = loop_state.shutdown.notified() => {}
                }
            });
            Self {
                _directory: directory,
                endpoint,
                state,
                accept_task,
                sound_task,
            }
        }

        async fn connect(&self) -> SessionStream {
            tokio::time::timeout(TEST_DEADLINE, self.endpoint.connect())
                .await
                .expect("connect did not complete")
                .expect("connect to test endpoint")
        }

        fn tracked_count(&self) -> usize {
            self.state.connection_tasks.lock().unwrap().len()
        }
    }

    impl Drop for TestListener {
        fn drop(&mut self) {
            self.accept_task.abort();
            self.state.abort_all_connection_tasks();
            self.sound_task.abort();
        }
    }

    async fn attach(stream: &mut SessionStream) -> Vec<ServerEvent> {
        write_frame(
            stream,
            &ClientRequest::Attach {
                session: "admission-test".to_string(),
                hello: Default::default(),
            },
        )
        .await
        .expect("send Attach");
        read_attach_events(stream).await
    }

    async fn read_attach_events(stream: &mut SessionStream) -> Vec<ServerEvent> {
        tokio::time::timeout(TEST_DEADLINE, async {
            let mut events = Vec::new();
            loop {
                let event: ServerEvent = read_frame(stream).await.expect("read attach event");
                let is_complete = matches!(event, ServerEvent::InitialStateSyncComplete);
                events.push(event);
                if is_complete {
                    return events;
                }
            }
        })
        .await
        .expect("attach reply did not complete")
    }

    #[tokio::test]
    async fn full_connection_registry_preserves_queued_bytes_then_reaps_and_reaccepts() {
        let listener = TestListener::start(1).await;
        let mut admitted = listener.connect().await;
        let initial_events = attach(&mut admitted).await;
        assert!(matches!(
            initial_events
                .iter()
                .find(|event| matches!(event, ServerEvent::PaneStateSnapshot { .. })),
            Some(ServerEvent::PaneStateSnapshot { .. })
        ));

        for cycle in 0..4 {
            let mut queued = listener.connect().await;
            let wrong_session = format!("wrong-session-{cycle}");
            // Both frames are submitted while the previous admitted stream
            // occupies the only slot. Their bytes must survive in transport.
            write_frame(
                &mut queued,
                &ClientRequest::Attach {
                    session: wrong_session.clone(),
                    hello: Default::default(),
                },
            )
            .await
            .expect("queue wrong-session Attach");
            write_frame(
                &mut queued,
                &ClientRequest::Attach {
                    session: "admission-test".to_string(),
                    hello: Default::default(),
                },
            )
            .await
            .expect("queue valid Attach");
            assert_eq!(listener.tracked_count(), 1, "cycle {cycle} exceeded limit");
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(150),
                    read_frame::<ServerEvent, _>(&mut queued),
                )
                .await
                .is_err(),
                "cycle {cycle} received a reply before capacity was released"
            );

            write_frame(&mut admitted, &ClientRequest::Detach)
                .await
                .expect("detach admitted connection");
            // Detach drains the captured final broadcast prefix before EOF.
            // A prior wrong-session request can leave feedback after attach's
            // sync marker; require closure without discarding that contract.
            tokio::time::timeout(TEST_DEADLINE, async {
                while read_frame::<ServerEvent, _>(&mut admitted).await.is_ok() {}
            })
            .await
            .expect("Detach must drain final events and close the prior stream");

            let first_reply: ServerEvent = tokio::time::timeout(TEST_DEADLINE, async {
                loop {
                    match read_frame(&mut queued).await {
                        Ok(ServerEvent::BlockingErrorsSnapshot { .. }) => {}
                        other => return other,
                    }
                }
            })
            .await
            .expect("queued request was not admitted")
            .expect("read queued error reply");
            assert!(
                matches!(first_reply, ServerEvent::Error { message } if message.contains(wrong_session.as_str())),
                "cycle {cycle} lost or reordered its first request"
            );
            let remaining = read_attach_events(&mut queued).await;
            // The rejected first request also broadcasts retained session
            // feedback. It may precede the subsequent valid attach snapshot.
            let snapshot_index = remaining
                .iter()
                .position(|event| matches!(event, ServerEvent::PaneStateSnapshot { .. }))
                .expect("valid attach must establish its authoritative tree");
            assert!(
                remaining[..snapshot_index].iter().all(
                    |event| matches!(event, ServerEvent::BlockingErrorsSnapshot { errors }
                    if errors.iter().any(|error| error.message.contains(wrong_session.as_str())))
                        || matches!(event, ServerEvent::ResourceObservationFailed { .. })
                ),
                "only refused-request feedback or an independent resource warning may precede attachment"
            );
            assert!(
                remaining[snapshot_index..].iter().any(
                    |event| matches!(event, ServerEvent::BlockingErrorsSnapshot { errors }
                    if errors.iter().any(|error| error.message.contains(wrong_session.as_str())))
                ),
                "attachment must replay the retained request failure"
            );
            assert_eq!(
                listener.tracked_count(),
                1,
                "cycle {cycle} retained a completed handle"
            );
            admitted = queued;
        }
    }

    #[tokio::test]
    async fn shutdown_wakes_while_all_connection_slots_are_occupied() {
        let mut listener = TestListener::start(1).await;
        let mut admitted = listener.connect().await;
        attach(&mut admitted).await;
        assert!(
            listener.state.has_terminal_subscribers(NodeId(999)),
            "legacy Attach must own an all-pane terminal subscription"
        );
        let mut queued = listener.connect().await;
        write_frame(
            &mut queued,
            &ClientRequest::Attach {
                session: "admission-test".to_string(),
                hello: Default::default(),
            },
        )
        .await
        .expect("queue request during saturation");
        assert_eq!(listener.tracked_count(), 1);

        listener.state.shutdown.notify_one();
        tokio::time::timeout(TEST_DEADLINE, &mut listener.accept_task)
            .await
            .expect("shutdown did not cancel saturated accept")
            .expect("accept task panicked");
        // Abort the handles directly: `abort_all_connection_tasks` also closes
        // the ordered event journal, which this test reuses for the fresh
        // connection that must be admitted after the aborted handle is reaped.
        for task in listener.state.connection_tasks.lock().unwrap().iter() {
            task.abort();
        }
        // Attach now sends a resource snapshot before the abort closes the
        // stream, so skip any events already queued and require the close.
        tokio::time::timeout(TEST_DEADLINE, async {
            while read_frame::<ServerEvent, _>(&mut admitted).await.is_ok() {}
        })
        .await
        .expect("aborted admitted peer remained open");
        assert!(
            !listener.state.has_terminal_subscribers(NodeId(999)),
            "aborting the joined connection must drop its terminal subscription"
        );
        assert_eq!(
            listener.tracked_count(),
            1,
            "the aborted owner remains tracked until admission reaps its handle"
        );

        // Shutdown closes the ordered journal, so this state cannot serve a
        // replacement Attach. Reap the aborted original without clearing the
        // registry by hand. The separate Detach test covers live reacceptance.
        drop(admitted);
        drop(queued);
        tokio::time::timeout(TEST_DEADLINE, wait_for_connection_slot(&listener.state, 1))
            .await
            .expect("aborted connection did not retire");
        assert_eq!(
            listener.tracked_count(),
            0,
            "aborted connection handle was not reaped"
        );
    }
}
