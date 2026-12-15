//! One attached client connection: reads `ClientRequest` frames, dispatches
//! them via [`crate::ipc::handlers`], and writes back both this
//! connection's own direct replies and every broadcast `ServerEvent` the
//! session produces while attached.
//!
//! Structured as two concurrently-polled loops (reader, writer) inside a
//! *single* spawned task, not two separately-spawned tasks -- `tokio::join!`
//! polls both as plain futures without an extra `tokio::spawn` each, so
//! the one `JoinHandle` the caller tracks (`ServerState::track_connection_task`)
//! cancels both at once. Splitting into two independently-spawned tasks
//! would mean two handles to track and cancel together for what is really
//! one logical connection.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use ilium_ipc::{ClientRequest, FrameReader, FrameWriter, ServerEvent};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};

use super::direct_events::{DirectEventReceiver, DirectEventSender, QueuedServerEvent};
use crate::ipc::handlers;
use crate::state::ServerState;

#[cfg(test)]
fn initialize_fixture_execution(state: &ServerState) {
    let execution =
        crate::execution::ServerExecution::start().expect("isolated connection execution bank");
    let journal_quota = execution.quota_group();
    assert!(state.execution.set(execution).is_ok());
    assert!(state.events.initialize_journal(journal_quota));
}

/// Bound on this connection's own direct-reply queue (`Attach` snapshots,
/// per-request errors, resize/key/mouse acks). A slow or stalled client
/// still gets backpressured -- `handlers::send_direct` awaits capacity --
/// rather than letting the queue grow without bound while `write_replies`
/// is stuck on a blocked socket write.
const DIRECT_CHANNEL_CAPACITY: usize = 64;

/// Bound on low-frequency right-panel subscription transitions. The client
/// coalesces repeated values before sending; this queue exists only to carry
/// focus/split changes from the request reader to the connection writer that
/// owns terminal delivery watermarks.
const STREAM_CONTROL_CHANNEL_CAPACITY: usize = 8;

/// Upper bound on how many panes one interactive client may subscribe to at
/// once. The TUI's right panel shows at most a 2x2 grid, so anything past the
/// first four requested panes is stream demand no client can actually render.
/// Both the reader-side demand registration and the writer-side selection must
/// truncate identically, or the session-wide demand index and this
/// connection's delivery filter would disagree about which panes stream.
const MAX_VISIBLE_TERMINAL_SUBSCRIPTIONS: usize = 4;

enum StreamControl {
    /// A compatibility attach or diagnostic consumer needs every terminal's
    /// live output after its complete replay has established parser state.
    StreamAllTerminals,
    /// An interactive attach starts metadata-only. Until the client names its
    /// right-panel panes, no raw terminal bytes may cross this connection.
    StreamNoTerminals,
    SetVisiblePanes(Vec<ilium_core::NodeId>),
    /// The client released its parser state for these panes; forget what was
    /// delivered so the next subscription replays their journal in full.
    DiscardDelivery(Vec<ilium_core::NodeId>),
}

/// Returns whether request intake must wait until the connection writer has
/// applied this control change. Attach controls establish the replay cutover,
/// whereas a subsequent visible-pane selection only changes output demand and
/// must never delay PTY input behind that output.
fn stream_control_requires_request_barrier(control: &StreamControl) -> bool {
    !matches!(
        control,
        StreamControl::SetVisiblePanes(_) | StreamControl::DiscardDelivery(_)
    )
}

/// Progress-monitor commands use one correlated reply and never render a
/// terminal.  Long-lived `ilium progress wait` clients must therefore not
/// inherit the legacy pre-attach all-terminal subscription.
fn progress_monitor_request_does_not_need_terminal_stream(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::CheckPaneProgressMonitor { .. }
            | ClientRequest::SetPaneProgressMonitor { .. }
            | ClientRequest::GetPaneProgressMonitorStatus { .. }
            | ClientRequest::ClearPaneProgressMonitor { .. }
            | ClientRequest::WaitPaneProgressMonitor { .. }
    )
}

struct StreamControlCommand {
    control: StreamControl,
    applied: oneshot::Sender<()>,
}

enum VisibleRecoveryWait<T> {
    Prefix(T),
    Superseded {
        pane_ids: Vec<ilium_core::NodeId>,
        applied: oneshot::Sender<()>,
    },
}

/// Waits for a bounded recovery prefix while allowing a newer visible-pane
/// selection to replace the current replay. Other controls are retained and
/// applied after the current selection reaches its captured watermark, so
/// their FIFO semantics and frame boundaries stay intact.
async fn wait_for_visible_recovery_prefix<T>(
    prefix: impl Future<Output = T>,
    stream_control_rx: &mut mpsc::Receiver<StreamControlCommand>,
    pending_stream_control: &mut Option<StreamControlCommand>,
    is_stream_control_open: &mut bool,
) -> VisibleRecoveryWait<T> {
    tokio::pin!(prefix);
    loop {
        tokio::select! {
            biased;
            command = stream_control_rx.recv(), if *is_stream_control_open && pending_stream_control.is_none() => {
                match command {
                    Some(StreamControlCommand {
                        control: StreamControl::SetVisiblePanes(pane_ids),
                        applied,
                    }) => return VisibleRecoveryWait::Superseded { pane_ids, applied },
                    Some(command) => *pending_stream_control = Some(command),
                    None => *is_stream_control_open = false,
                }
            }
            result = &mut prefix => return VisibleRecoveryWait::Prefix(result),
        }
    }
}

enum TerminalStreamSelection {
    /// The safe initial state for a freshly accepted connection. This avoids
    /// doing client-side parsing work for every pane during the interactive
    /// attach handshake, before the client has reported its viewport.
    None,
    All,
    Visible(HashSet<ilium_core::NodeId>),
}

impl TerminalStreamSelection {
    fn includes(&self, pane_id: ilium_core::NodeId) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Visible(pane_ids) => pane_ids.contains(&pane_id),
        }
    }
}

/// RAII contribution of one connection to the session-wide raw-terminal
/// demand index. Socket errors, detach, and task cancellation all drop this
/// guard and therefore cannot leave a pane permanently marked as visible.
struct TerminalSubscriptionGuard {
    state: Arc<ServerState>,
    is_all_panes: bool,
    pane_ids: HashSet<ilium_core::NodeId>,
}

impl TerminalSubscriptionGuard {
    fn new(state: Arc<ServerState>) -> Self {
        Self {
            state,
            is_all_panes: false,
            pane_ids: HashSet::new(),
        }
    }

    fn set_all(&mut self) {
        self.replace(true, HashSet::new());
    }

    fn set_visible(&mut self, pane_ids: HashSet<ilium_core::NodeId>) {
        self.replace(false, pane_ids);
    }

    fn replace(&mut self, is_all_panes: bool, pane_ids: HashSet<ilium_core::NodeId>) {
        self.state.replace_terminal_subscriptions(
            self.is_all_panes,
            &self.pane_ids,
            is_all_panes,
            &pane_ids,
        );
        self.is_all_panes = is_all_panes;
        self.pane_ids = pane_ids;
    }
}

impl Drop for TerminalSubscriptionGuard {
    fn drop(&mut self) {
        self.state.replace_terminal_subscriptions(
            self.is_all_panes,
            &self.pane_ids,
            false,
            &HashSet::new(),
        );
    }
}

/// Per-connection replay phase shared by the request reader and event writer.
/// Connections may issue lifecycle commands before attaching. Monitoring-only
/// connections discard session broadcasts while continuing to drain journals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachPhase {
    Open,
    Replaying,
    Ready,
    /// A direct monitoring read needs replies, not the session tree stream.
    Monitoring,
}

/// Requests whose every reply travels on the requesting connection's direct
/// channel. A connection that opens with one of them is a CLI command, not a
/// renderer, so it stops receiving session broadcasts (see `AttachPhase`).
fn is_direct_reply_only_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::WaitPaneProgressMonitor { .. }
            | ClientRequest::GetPaneProgressMonitorStatus { .. }
            | ClientRequest::SetPaneProgressMonitor { .. }
            | ClientRequest::CheckPaneProgressMonitor { .. }
            | ClientRequest::ClearPaneProgressMonitor { .. }
            | ClientRequest::Resource { .. }
    )
}

/// Normal disconnects drain final replies. A failed attach seed must instead
/// drop its writer immediately, releasing the journal cursor that can retain
/// the very General storage the seed could not admit.
enum RequestReaderExit {
    DrainReplies,
    CloseImmediately,
}

/// Drives one accepted connection to completion: concurrently reads
/// requests (dispatching each one) and writes replies/broadcasts, until
/// either side signals the connection is done (client disconnected, a
/// `Detach`/`KillSession` request was handled, or the write side's stream
/// closed).
pub(crate) async fn handle_session(
    state: Arc<ServerState>,
    stream: ilium_transport::SessionStream,
) {
    let peer_process_id = stream.peer_process_id();
    let origin = crate::resources::RequestOrigin::Socket(peer_process_id);
    handle_with_peer(state, stream, peer_process_id, origin).await;
}

#[cfg(test)]
pub async fn handle<S>(state: Arc<ServerState>, stream: S)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    handle_with_peer(state, stream, None, Default::default()).await;
}

async fn handle_with_peer<S>(
    state: Arc<ServerState>,
    stream: S,
    peer_process_id: Option<u32>,
    origin: crate::resources::RequestOrigin,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let Some(execution) = state.execution.get() else {
        tracing::error!("connection accepted before server execution was initialized");
        return;
    };
    let (direct_tx, direct_rx) =
        DirectEventSender::admitted_channel(DIRECT_CHANNEL_CAPACITY, execution.client.clone());
    let direct_tx = direct_tx.with_origin(origin);
    let (stream_control_tx, stream_control_rx) = mpsc::channel(STREAM_CONTROL_CHANNEL_CAPACITY);
    let broadcast_rx = state.events.subscribe_shared();
    let ordered_subscription = match state.events.subscribe_ordered() {
        Ok(subscription) => subscription,
        Err(error) => {
            tracing::warn!(
                ?error,
                "connection could not join the ordered event journal"
            );
            return;
        }
    };
    // A connection subscribes to broadcasts before its Attach request is
    // handled so it cannot miss output produced during the handshake. The
    // writer must nevertheless hold those broadcasts until the complete
    // attach replay is queued: otherwise a busy pane can send sequence N+1,
    // then the client's later replay through N resets its parser and erases
    // N+1 permanently. A watch channel lets the writer keep draining the
    // bounded direct queue while the attach handler fills it, without ever
    // admitting a broadcast across that cutover boundary.
    let (attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Open);

    let reader = read_requests_with_peer(
        Arc::clone(&state),
        read_half,
        direct_tx,
        attach_phase_tx,
        stream_control_tx,
        peer_process_id,
    );
    let writer = write_replies_ordered(
        write_half,
        broadcast_rx,
        ordered_subscription,
        direct_rx,
        attach_phase_rx,
        stream_control_rx,
        Some(Arc::clone(&state)),
    );
    tokio::pin!(reader, writer);
    tokio::select! {
        // A completed reader may have queued final replies: let the writer
        // drain them. A failed writer, however, must cancel the idle reader
        // and release this connection's subscriptions immediately.
        outcome = &mut reader => {
            if matches!(outcome, RequestReaderExit::DrainReplies) {
                writer.await;
            }
        },
        () = &mut writer => {},
    }
}

/// Reads and dispatches `ClientRequest` frames until the stream ends, a
/// frame fails to decode, or a request signals the connection should
/// close. A per-request handling failure is reported back to this
/// connection alone (via `direct_tx`, inside `handlers::handle_request`)
/// and never stops the loop -- one malformed or rejected request must not
/// end the whole connection, only the request that caused it.
#[cfg(test)]
async fn read_requests<R>(
    state: Arc<ServerState>,
    read_half: R,
    direct_tx: DirectEventSender,
    attach_phase_tx: watch::Sender<AttachPhase>,
    stream_control_tx: mpsc::Sender<StreamControlCommand>,
) -> RequestReaderExit
where
    R: AsyncRead + Unpin,
{
    read_requests_with_peer(
        state,
        read_half,
        direct_tx,
        attach_phase_tx,
        stream_control_tx,
        None,
    )
    .await
}

async fn read_requests_with_peer<R>(
    state: Arc<ServerState>,
    read_half: R,
    direct_tx: DirectEventSender,
    attach_phase_tx: watch::Sender<AttachPhase>,
    stream_control_tx: mpsc::Sender<StreamControlCommand>,
    peer_process_id: Option<u32>,
) -> RequestReaderExit
where
    R: AsyncRead + Unpin,
{
    static NEXT_CONNECTION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let connection_id = NEXT_CONNECTION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut frame_reader = FrameReader::new(read_half);
    let preparation = match codec_client(Some(&state), true) {
        Ok(preparation) => preparation,
        Err(error) => {
            tracing::warn!(%error, "server decoder bootstrap failed");
            return RequestReaderExit::CloseImmediately;
        }
    };
    let mut terminal_subscription_guard = TerminalSubscriptionGuard::new(Arc::clone(&state));
    let mut has_terminal_stream_selection = false;
    // Connection ownership bounds work and aborts queries on disconnect.
    let mut repository_queries = tokio::task::JoinSet::new();
    let mut resource_waits = tokio::task::JoinSet::new();
    let mut monitoring_waits = tokio::task::JoinSet::new();
    // Connection-owned tasks are cancelled when the connection closes.
    let mut resource_snapshot = tokio::task::JoinSet::new();
    let mut screen_watches = tokio::task::JoinSet::new();
    // A private subscription belongs to this connection, never a broadcast.
    let mut polling_feeds = tokio::task::JoinSet::new();

    loop {
        let decoded = tokio::select! {
            biased;
            // `write_replies` drops `direct_rx` on every exit path, not only
            // the ones already covered by this loop's own EOF/decode-error
            // breaks -- a failed socket write, a lost broadcast sender, or
            // server shutdown all end it while this reader could otherwise
            // stay parked on `frame_reader.read()` indefinitely (the peer's
            // read half can outlive our write failure). Once the writer is
            // gone, every reply this loop would produce is silently dropped
            // by `handlers::send_direct` anyway, so continuing to read only
            // leaks this task's socket half and this connection's
            // `terminal_subscription_guard` contribution until the peer
            // eventually disconnects or the whole server shuts down.
            () = direct_tx.closed() => break,
            read_result = decode_client_request(&mut frame_reader, &preparation, connection_id) => match read_result {
                Ok(request) => request,
                Err(ilium_ipc::IpcError::Io(io_error))
                    if io_error.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    // The peer closed the connection between frames -- the
                    // normal way a client disconnects, not an error.
                    break;
                }
                Err(error) => {
                    tracing::warn!("connection closed after a frame read/decode error: {error}");
                    break;
                }
            },
        };

        let request = decoded.view();
        // `ilium progress ...` and `ilium resource ...` connections never
        // attach and read only their direct replies. Without this fence each
        // long-lived wait was sent, and had to decode, the whole session
        // metadata stream. An attached client is already past `Open`.
        if *attach_phase_tx.borrow() == AttachPhase::Open && is_direct_reply_only_request(request) {
            attach_phase_tx.send_replace(AttachPhase::Monitoring);
        }
        if let ClientRequest::SubscribePollingEvidence {
            request_id,
            subscription,
        } = request
        {
            // A private detector connection consumes direct evidence only.
            // Fence session broadcasts before any admission work or reply,
            // including rejected subscriptions and replacements.
            attach_phase_tx.send_replace(AttachPhase::Monitoring);
            // Retire the exact old subscription before accepting or rejecting
            // its replacement; completed/cancelled handles cannot accumulate.
            polling_feeds.shutdown().await;
            // Validate the borrowed fields before allocating a second payload.
            let bounded = [
                &subscription.expected_server_incarnation,
                &subscription.leader_epoch,
            ]
            .iter()
            .all(|value| !value.is_empty() && value.len() <= 256);
            let admitted = if bounded {
                match state.execution.get() {
                    Some(execution) => match state
                        .polling
                        .admit_feed(peer_process_id, subscription.clone(), &execution.client)
                        .await
                    {
                        Ok(admitted) => Some(admitted),
                        Err(error) => {
                            state.record_blocking_error(None, "polling_feed_admission", &error);
                            None
                        }
                    },
                    None => None,
                }
            } else {
                None
            };
            let accepted = admitted
                .as_ref()
                .is_some_and(|value| value.view().is_some());
            let reply = if accepted {
                ilium_ipc::polling::PollingReply::EvidenceSubscribed {
                    server_incarnation: state.polling.incarnation().to_string(),
                }
            } else {
                ilium_ipc::polling::PollingReply::Rejected(
                    ilium_ipc::polling::PollingRejection::Unauthorized,
                )
            };
            if direct_tx
                .send(ServerEvent::Polling {
                    request_id: *request_id,
                    reply,
                })
                .await
                .is_err()
            {
                break;
            }
            if accepted {
                if let Some(admitted) = admitted {
                    polling_feeds.spawn(crate::polling_feed::run(
                        Arc::clone(&state),
                        *request_id,
                        admitted,
                        direct_tx.clone(),
                    ));
                }
            }
            continue;
        }

        if let ClientRequest::SetStatusScreenWatches { revision, watches } = request {
            // Validated and replaced as a whole, so a refused set never runs
            // partially. The client fences every observation by revision and
            // has already moved to this one, so a refused set also stops the
            // previous revision's observer: its answers would be discarded on
            // arrival, and the client keeps every watch Unknown until a valid
            // revision arrives. An empty set spawns nothing.
            let compiled = crate::status_screen_watch::compile_wire(watches);
            let rejection = compiled.as_ref().err().cloned();
            crate::status_screen_watch::replace_revision(
                &mut screen_watches,
                Arc::clone(&state),
                *revision,
                compiled.unwrap_or_default(),
                direct_tx.clone(),
            );
            if let Some(error) = rejection {
                tracing::warn!(
                    revision = *revision,
                    watch_id = ?error.watch_id,
                    message = %error.message,
                    "status screen watch set refused; every watch stays unknown"
                );
                let _ = direct_tx
                    .send(ServerEvent::StatusScreenWatchesRejected(
                        error.into_rejection(*revision),
                    ))
                    .await;
            }
            continue;
        }
        if let ClientRequest::NewPane { request_id, .. } = request {
            ilium_platform::startup_timing::record("request_received", *request_id, 0, 0, 0);
        }
        let request_name = request.diagnostic_name();
        if request.is_high_frequency_diagnostic() {
            tracing::debug!(request_name, "client request received");
        } else {
            tracing::info!(request_name, "client request received");
        }
        if let ClientRequest::KeyInput {
            pane_id,
            bytes,
            submission: Some(submission),
        }
        | ClientRequest::UserKeyInput {
            pane_id,
            bytes,
            submission: Some(submission),
            ..
        } = &request
        {
            tracing::info!(
                request_name,
                ?pane_id,
                ?submission,
                byte_count = bytes.len(),
                "terminal submission received"
            );
        }
        if let ClientRequest::SubmitTerminalText {
            pane_id,
            text,
            source,
        } = &request
        {
            tracing::info!(
                request_name,
                ?pane_id,
                ?source,
                text_bytes = text.len(),
                "terminal text submission received"
            );
        }

        let stream_control = match &request {
            ClientRequest::SetVisiblePanes { pane_ids } => {
                terminal_subscription_guard.set_visible(
                    pane_ids
                        .iter()
                        .copied()
                        .take(MAX_VISIBLE_TERMINAL_SUBSCRIPTIONS)
                        .collect(),
                );
                has_terminal_stream_selection = true;
                Some(StreamControl::SetVisiblePanes(pane_ids.clone()))
            }
            ClientRequest::DiscardTerminalDelivery { pane_ids } => {
                Some(StreamControl::DiscardDelivery(pane_ids.clone()))
            }
            ClientRequest::Attach { .. } => {
                terminal_subscription_guard.set_all();
                has_terminal_stream_selection = true;
                Some(StreamControl::StreamAllTerminals)
            }
            ClientRequest::AttachInteractive { .. } => {
                terminal_subscription_guard.set_visible(HashSet::new());
                has_terminal_stream_selection = true;
                Some(StreamControl::StreamNoTerminals)
            }
            _ if !has_terminal_stream_selection
                && progress_monitor_request_does_not_need_terminal_stream(request) =>
            {
                terminal_subscription_guard.set_visible(HashSet::new());
                has_terminal_stream_selection = true;
                Some(StreamControl::StreamNoTerminals)
            }
            _ if !has_terminal_stream_selection => {
                // Lifecycle clients historically issue commands before an
                // Attach. Preserve their all-terminal stream contract, while
                // the TUI's first AttachInteractive request opts out before
                // it can create or write a pane.
                terminal_subscription_guard.set_all();
                has_terminal_stream_selection = true;
                Some(StreamControl::StreamAllTerminals)
            }
            _ => None,
        };
        if let Some(stream_control) = stream_control {
            // A visible-pane change can require replaying the whole retained
            // terminal journal.  The writer owns that ordered replay, but a
            // following KeyInput must reach the PTY while the user's terminal
            // is still draining it; waiting for `applied_rx` here used to
            // make keyboard latency proportional to replay size.
            let requires_request_barrier = stream_control_requires_request_barrier(&stream_control);
            let (applied_tx, applied_rx) = oneshot::channel();
            let command = StreamControlCommand {
                control: stream_control,
                applied: applied_tx,
            };
            if !requires_request_barrier {
                if stream_control_tx.send(command).await.is_err() {
                    break;
                }
                // The writer still applies selections in FIFO order and
                // repairs their journals before live bytes resume. Only the
                // request reader proceeds independently, so keyboard input
                // is not a hostage to output bandwidth.
                continue;
            }
            // No request handler has started: abandoning this barrier cannot
            // cancel accepted mutations or recovery. Include queue admission
            // so preceding visible-pane controls cannot defeat the deadline.
            let started = tokio::time::Instant::now();
            let barrier = async {
                stream_control_tx.send(command).await.map_err(|_| ())?;
                applied_rx.await.map_err(|_| ())
            };
            match request_stage(
                tokio::time::timeout(std::time::Duration::from_secs(30), barrier),
                &preparation,
                connection_id,
                "attach_stream_barrier",
                request_name,
                0,
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(())) => return RequestReaderExit::CloseImmediately,
                Err(_) => {
                    tracing::warn!(
                        connection_id,
                        request_name,
                        stage = "attach_stream_barrier",
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        tenant = ?preparation.foundation.usage(),
                        process = ?preparation.quota_group().snapshot(),
                        "initial request stream barrier deadline expired; closing connection and releasing its journal cursor before handler dispatch"
                    );
                    return RequestReaderExit::CloseImmediately;
                }
            }
        }

        if let ClientRequest::MonitoringAck {
            request_id,
            consumer,
            cursor,
        } = request
        {
            if *attach_phase_tx.borrow() == AttachPhase::Open {
                attach_phase_tx.send_replace(AttachPhase::Monitoring);
            }
            let result = crate::monitoring_query::acknowledge(&state.events, consumer, cursor).map(
                |sequence| {
                    format!(
                        "{}:{sequence}",
                        state
                            .events
                            .monitoring
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .epoch()
                    )
                },
            );
            let _ = direct_tx
                .send(ServerEvent::MonitoringAck {
                    request_id: *request_id,
                    result,
                })
                .await;
            continue;
        }
        if let ClientRequest::MonitoringEvents { request_id, query } = request {
            let monitoring_only = *attach_phase_tx.borrow() == AttachPhase::Open;
            if monitoring_only {
                attach_phase_tx.send_replace(AttachPhase::Monitoring);
            }
            while monitoring_waits.try_join_next().is_some() {}
            if monitoring_waits.len() >= 128 {
                let _ = direct_tx
                    .send(ServerEvent::MonitoringEvents {
                        request_id: *request_id,
                        result: Err("too many monitoring subscriptions".into()),
                    })
                    .await;
            } else {
                let wait_state = Arc::clone(&state);
                let replies = direct_tx.clone();
                let query = query.clone();
                let request_id = *request_id;
                monitoring_waits.spawn(async move {
                    let result =
                        crate::monitoring_query::read_query_with_state(&wait_state, &query).await;
                    let _ = replies
                        .send(ServerEvent::MonitoringEvents { request_id, result })
                        .await;
                });
            }
            continue;
        }
        if let ClientRequest::Resource {
            request_id,
            request: resource_request,
        } = request
        {
            if matches!(
                resource_request.operation,
                ilium_ipc::resource::ResourceOperation::Wait { .. }
                    | ilium_ipc::resource::ResourceOperation::ValidateInvocation { .. }
            ) {
                while resource_waits.try_join_next().is_some() {}
                if resource_waits.len() >= 128 {
                    let _ = direct_tx
                        .send(ServerEvent::ResourceResult {
                            request_id: *request_id,
                            result: Err(ilium_ipc::resource::ResourceError {
                                code: "capacity".into(),
                                message: "Too many resource wait subscriptions".into(),
                            }),
                        })
                        .await;
                } else {
                    let wait_state = Arc::clone(&state);
                    let replies = direct_tx.clone();
                    let request = resource_request.clone();
                    let request_id = *request_id;
                    resource_waits.spawn(async move {
                        crate::resources::handle(&wait_state, request_id, request, &replies).await;
                    });
                }
                continue;
            }
        }
        if let ClientRequest::QueryRepoFacts {
            request_id,
            project,
        } = request
        {
            while repository_queries.try_join_next().is_some() {}
            if repository_queries.len() >= 8 {
                let _ = direct_tx
                    .send(ServerEvent::RepoFactsReported {
                        request_id: *request_id,
                        project: *project,
                        result: Err("too many pending repository queries; retry shortly".into()),
                    })
                    .await;
            } else {
                let query_state = Arc::clone(&state);
                let replies = direct_tx.clone();
                let query = ClientRequest::QueryRepoFacts {
                    request_id: *request_id,
                    project: *project,
                };
                repository_queries.spawn(async move {
                    handlers::handle_request(&query_state, query, &replies).await;
                });
            }
            continue;
        }

        let completes_attach = matches!(
            &request,
            ClientRequest::Attach { .. } | ClientRequest::AttachInteractive { .. }
        );
        let refresh_resources = match &request {
            ClientRequest::Attach { session, .. }
            | ClientRequest::AttachInteractive { session, .. } => session == &state.session_name,
            _ => false,
        };
        if completes_attach {
            // Switch phases before the handler awaits or snapshots replay so
            // output produced after the cutover cannot pass the direct batch.
            attach_phase_tx.send_replace(AttachPhase::Replaying);
        }
        // Deep mutation handlers need their own poll stack rather than the
        // connection reader/writer and retained-decoding frames below them.
        // Await this one owned task before reading the next request: ordering
        // and attach replay barriers remain unchanged. Move the retained
        // request into it so cancellation keeps its reservation with the work.
        let request_state = Arc::clone(&state);
        let request_replies = direct_tx.clone();
        let request_task = crate::task_guard::AbortOnDropHandle::new(tokio::spawn(async move {
            let should_close = decoded
                .map_async(|request| async {
                    handlers::handle_request(&request_state, request, &request_replies).await
                })
                .await;
            *should_close.view()
        }));
        let should_close = match request_stage(
            request_task.join(),
            &preparation,
            connection_id,
            "request_handler",
            request_name,
            0,
        )
        .await
        {
            Ok(should_close) => should_close,
            Err(error) => {
                // End this connection on handler failure; never dispatch the
                // next mutation after an unknown partial request outcome.
                tracing::warn!(%error, "client request task failed; closing connection");
                if completes_attach {
                    return RequestReaderExit::CloseImmediately;
                }
                break;
            }
        };
        // `handle_attach` only returns after every tree/replay/metadata event
        // has entered `direct_tx`. Publishing the phase transition here gives
        // the writer a precise barrier rather than relying on a momentarily
        // empty direct queue or scheduler timing.
        if completes_attach {
            if should_close {
                // Keep Replaying: no complete seed boundary was published.
                // Do not await writer drain, which could retain our cursor.
                return RequestReaderExit::CloseImmediately;
            }
            attach_phase_tx.send_replace(AttachPhase::Ready);
            if refresh_resources {
                resource_snapshot.abort_all();
                while resource_snapshot.try_join_next().is_some() {}
                let snapshot_state = Arc::clone(&state);
                let replies = direct_tx.clone();
                resource_snapshot.spawn(async move {
                    crate::resources::send_snapshot(&snapshot_state, &replies).await;
                });
            }
        }
        if should_close {
            break;
        }
    }
    RequestReaderExit::DrainReplies
}

/// Forwards direct replies and session events from the ordered journal and
/// legacy broadcast to this client. A journal cursor advances only after its
/// event is flushed or intentionally filtered. Production connections use
/// `write_replies_ordered`; this journal-less form is kept for tests.
#[cfg(test)]
async fn write_replies<W, E>(
    write_half: W,
    broadcast_rx: tokio::sync::broadcast::Receiver<E>,
    direct_rx: DirectEventReceiver,
    attach_phase_rx: watch::Receiver<AttachPhase>,
    stream_control_rx: mpsc::Receiver<StreamControlCommand>,
    resynchronization_state: Option<Arc<ServerState>>,
) where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>> + Clone,
{
    write_replies_inner(
        write_half,
        broadcast_rx,
        None,
        direct_rx,
        attach_phase_rx,
        stream_control_rx,
        resynchronization_state,
    )
    .await;
}

async fn write_replies_ordered<W, E>(
    write_half: W,
    broadcast_rx: tokio::sync::broadcast::Receiver<E>,
    ordered_rx: crate::state::OrderedEventSubscription,
    direct_rx: DirectEventReceiver,
    attach_phase_rx: watch::Receiver<AttachPhase>,
    stream_control_rx: mpsc::Receiver<StreamControlCommand>,
    resynchronization_state: Option<Arc<ServerState>>,
) where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>> + Clone,
{
    write_replies_inner(
        write_half,
        broadcast_rx,
        Some(ordered_rx),
        direct_rx,
        attach_phase_rx,
        stream_control_rx,
        resynchronization_state,
    )
    .await;
}

/// Alternate ready session sources below the direct-reply and attach gates.
/// A dormant source never prevents its ready peer from making progress.
async fn select_session_source<O: std::future::Future, B: std::future::Future>(
    ordered: O,
    broadcast: B,
    prefer_broadcast: bool,
) -> Result<O::Output, B::Output> {
    tokio::pin!(ordered, broadcast);
    if prefer_broadcast {
        tokio::select! {
            biased;
            result = &mut broadcast => Err(result),
            result = &mut ordered => Ok(result),
        }
    } else {
        tokio::select! {
            biased;
            result = &mut ordered => Ok(result),
            result = &mut broadcast => Err(result),
        }
    }
}

async fn write_replies_inner<W, E>(
    write_half: W,
    mut broadcast_rx: tokio::sync::broadcast::Receiver<E>,
    ordered_rx: Option<crate::state::OrderedEventSubscription>,
    mut direct_rx: DirectEventReceiver,
    mut attach_phase_rx: watch::Receiver<AttachPhase>,
    mut stream_control_rx: mpsc::Receiver<StreamControlCommand>,
    resynchronization_state: Option<Arc<ServerState>>,
) where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>> + Clone,
{
    // This belongs to one connection writer, not the session: it records the
    // newest terminal journal sequence successfully written to this client so
    // a broadcast overrun repairs only genuinely missing panes.
    let mut delivered_terminal_sequences = HashMap::new();
    // Do not send a newly connected interactive client every pane's raw
    // output before it has declared the panes it can draw. A legacy Attach
    // switches this to `All` before its full replay is assembled.
    let mut terminal_stream_selection = TerminalStreamSelection::None;
    let mut is_stream_control_open = true;
    let mut is_ordered_journal_open = ordered_rx.is_some();
    let mut pending_stream_control = None;
    let mut is_attach_phase_open = true;
    let mut prefer_broadcast = false;
    let mut frame_writer = FrameWriter::new(write_half);

    loop {
        // Hidden-pane filtering and redundant journal entries can otherwise
        // spin without a pending socket operation on a Tokio worker.
        tokio::task::yield_now().await;
        let has_pending_stream_control = pending_stream_control.is_some();
        let ordered_journal_open = is_ordered_journal_open;
        // While an Attach handler is building its replay batch, drain direct
        // events but leave broadcasts queued. A later Attach returns to this
        // phase because reattachment has the same ordering contract.
        if *attach_phase_rx.borrow() == AttachPhase::Replaying {
            tokio::select! {
                biased;
                attach_changed = attach_phase_rx.changed(), if is_attach_phase_open => {
                    if attach_changed.is_err() {
                        is_attach_phase_open = false;
                    }
                    continue;
                },
                direct_event = direct_rx.recv_queued() => match direct_event {
                    Some(queued) => {
                        if let Err(error) = write_queued_server_event(
                            &mut frame_writer,
                            queued,
                            &mut delivered_terminal_sequences,
                            resynchronization_state.as_deref(),
                        )
                        .await
                        {
                            tracing::warn!("connection write failed during attach, closing: {error}");
                            return;
                        }
                        continue;
                    }
                    None => {
                        return;
                    }
                },
            }
        }

        let (event, is_session_event, producer_storage, journal_sequence) = tokio::select! {
            biased;
            // Direct replay must drain before live session events even after
            // Attach changes to Ready (Ready means queued, not yet flushed).
            direct_event = direct_rx.recv_queued() => match direct_event {
                Some(QueuedServerEvent { event, producer_storage }) => {
                    (Arc::new(event), false, producer_storage, None)
                },
                // The reader loop ended (Detach/KillSession/EOF/decode
                // error): no more requests will ever be dispatched on this
                // connection, so no more direct replies are coming either.
                // Blocking on future `broadcast_rx.recv()`s from here would
                // park this task -- and leak its write-half fd and
                // broadcast subscription -- for as long as the session
                // stays otherwise idle, since nothing would ever wake this
                // select to notice the reader is gone (see
                // `ServerState::track_connection_task`/
                // `abort_all_connection_tasks`, which only reap tracked
                // handles lazily on the next accept or at full server
                // shutdown). Any event already queued for this connection
                // (e.g. `KillSession`'s final `TreeSnapshot`, sent before
                // its handler returns and the reader loop exits) is still
                // worth flushing, so drain what's already pending and then
                // stop, rather than waiting indefinitely for more.
                None => {
                    if *attach_phase_rx.borrow() != AttachPhase::Monitoring {
                    drain_pending_broadcasts(
                        &mut broadcast_rx,
                        &mut frame_writer,
                        &terminal_stream_selection,
                        &mut delivered_terminal_sequences,
                        resynchronization_state.as_deref(),
                    )
                    .await;
                    }
                    break;
                }
            },
            attach_changed = attach_phase_rx.changed(), if is_attach_phase_open => {
                // Closure must not spin or discard buffered direct replies.
                if attach_changed.is_err() {
                    is_attach_phase_open = false;
                }
                continue;
            },
            stream_control = async {
                if let Some(command) = pending_stream_control.take() {
                    Some(command)
                } else {
                    stream_control_rx.recv().await
                }
            }, if is_stream_control_open || has_pending_stream_control => {
                match stream_control {
                    Some(command) => {
                        let StreamControlCommand { control, applied } = command;
                        let can_continue = match control {
                            StreamControl::StreamAllTerminals => {
                                terminal_stream_selection = TerminalStreamSelection::All;
                                let _ = applied.send(());
                                true
                            }
                            StreamControl::StreamNoTerminals => {
                                terminal_stream_selection = TerminalStreamSelection::None;
                                let _ = applied.send(());
                                true
                            }
                            StreamControl::DiscardDelivery(pane_ids) => {
                                for pane_id in pane_ids {
                                    delivered_terminal_sequences.remove(&pane_id);
                                }
                                let _ = applied.send(());
                                true
                            }
                            StreamControl::SetVisiblePanes(pane_ids) => {
                                if let Some(state) = &resynchronization_state {
                                    apply_visible_pane_selection(
                                        &mut frame_writer,
                                        state,
                                        &mut delivered_terminal_sequences,
                                        &mut terminal_stream_selection,
                                        pane_ids,
                                        applied,
                                        &mut stream_control_rx,
                                        &mut pending_stream_control,
                                        &mut is_stream_control_open,
                                    )
                                    .await
                                } else {
                                    terminal_stream_selection = TerminalStreamSelection::Visible(
                                        pane_ids
                                            .into_iter()
                                            .take(MAX_VISIBLE_TERMINAL_SUBSCRIPTIONS)
                                            .collect(),
                                    );
                                    let _ = applied.send(());
                                    true
                                }
                            }
                        };
                        if !can_continue {
                            break;
                        }
                    }
                    None => is_stream_control_open = false,
                }
                continue;
            },
            session_result = select_session_source(
                async {
                    match ordered_rx.as_ref().filter(|_| ordered_journal_open) {
                        Some(subscription) => subscription.recv().await,
                        None => std::future::pending().await,
                    }
                },
                broadcast_rx.recv(),
                prefer_broadcast,
            ) => match session_result {
                Ok(ordered_result) => {
                    prefer_broadcast = true;
                    match ordered_result {
                Ok(Some(event)) => {
                    let sequence = event.sequence;
                    (event.shared_event(), true, None, Some(sequence))
                }
                Ok(None) => {
                    is_ordered_journal_open = false;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(?error, "ordered server event journal lost its cursor; closing connection");
                    break;
                }
            }
                },
                Err(broadcast_result) => {
                    prefer_broadcast = false;
                    match broadcast_result {
                Ok(event) => (event.into(), true, None, None),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!("connection lagged behind the session broadcast, skipped {skipped} event(s)");
                    if let Some(state) = resynchronization_state.as_ref().filter(|_| *attach_phase_rx.borrow() != AttachPhase::Monitoring) {
                        if !write_resynchronization(
                            &mut frame_writer,
                            state,
                            &mut delivered_terminal_sequences,
                            &terminal_stream_selection,
                            Some(&mut direct_rx),
                        )
                        .await
                        {
                            break;
                        }
                    }
                    continue;
                }
                // The session's broadcast sender only drops with
                // `ServerState` itself, i.e. the whole server is gone --
                // nothing more this connection can do.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
                },
            },
        };

        if is_session_event && *attach_phase_rx.borrow() == AttachPhase::Monitoring {
            if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
                break;
            }
            continue;
        }
        if is_session_event && !should_forward_terminal_event(&event, &terminal_stream_selection) {
            if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
                break;
            }
            continue;
        }

        // Recovery can leave already-queued output at or below the replay
        // watermark in `broadcast_rx`. Do not spend socket bandwidth sending
        // bytes the client must discard, which otherwise helps recreate the
        // same overrun immediately after repair.
        if is_session_event && is_redundant_terminal_event(&event, &delivered_terminal_sequences) {
            if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
                break;
            }
            continue;
        }

        // A broadcast replay describes the forwarder's gap, not this
        // connection's gap. Repair from this writer's flushed watermark so
        // a current client does not serialize and parse an old full journal.
        // Direct Attach replays never pass through this branch.
        // An Attach phase change can race this select's direct reply. Origin,
        // rather than the sampled phase, keeps the full direct replay intact.
        let (event, producer_storage) = if is_session_event {
            match normalize_broadcast_terminal_replay(
                event,
                &delivered_terminal_sequences,
                resynchronization_state.as_deref(),
            )
            .await
            {
                Ok(Some(event)) => event,
                Ok(None) => {
                    if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
                        break;
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "broadcast replay recovery failed; closing connection to preserve byte ordering");
                    break;
                }
            }
        } else {
            (event, producer_storage)
        };

        // A merged frame can overlap a recovery watermark while still ending
        // above it. Replaying the overlapping prefix would duplicate raw
        // terminal bytes, while dropping the whole frame would lose its
        // suffix. Recover again from the authoritative pane journal instead,
        // which emits exactly the missing contiguous tail.
        if is_session_event
            && screen_update_requires_recovery(&event, &delivered_terminal_sequences)
        {
            if let Some(state) = &resynchronization_state {
                tracing::warn!("terminal output frame was not contiguous; resynchronizing");
                if !write_resynchronization(
                    &mut frame_writer,
                    state,
                    &mut delivered_terminal_sequences,
                    &terminal_stream_selection,
                    Some(&mut direct_rx),
                )
                .await
                {
                    break;
                }
                if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
                    break;
                }
                continue;
            }
        }

        if let Err(error) = write_server_event_with_storage(
            &mut frame_writer,
            event,
            producer_storage,
            &mut delivered_terminal_sequences,
            resynchronization_state.as_deref(),
        )
        .await
        {
            tracing::warn!("connection write failed, closing: {error}");
            break;
        }
        if !acknowledge_ordered_event(&ordered_rx, journal_sequence) {
            break;
        }
    }
}

fn acknowledge_ordered_event(
    subscription: &Option<crate::state::OrderedEventSubscription>,
    sequence: Option<u64>,
) -> bool {
    match (subscription, sequence) {
        (Some(subscription), Some(sequence)) => match subscription.acknowledge(sequence) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    sequence,
                    "could not acknowledge ordered server event"
                );
                false
            }
        },
        // Broadcast events carry no journal sequence and need no acknowledgment;
        // refusing them here closed every connection on its first broadcast.
        (_, None) => true,
        _ => false,
    }
}

async fn normalize_broadcast_terminal_replay<E>(
    event: E,
    delivered_terminal_sequences: &HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) -> Result<
    Option<(
        Arc<ServerEvent>,
        Option<Arc<ilium_execution::StorageAdmission>>,
    )>,
    String,
>
where
    E: Into<Arc<ServerEvent>>,
{
    let event = event.into();
    let ServerEvent::TerminalReplay { pane_id, .. } = event.as_ref() else {
        return Ok(Some((event, None)));
    };
    let Some(state) = state else {
        // Only isolated writer tests lack a server authority; production
        // connections always receive one when they attach.
        return Ok(Some((event, None)));
    };
    let pane_id = *pane_id;
    let after_sequence = delivered_terminal_sequences
        .get(&pane_id)
        .copied()
        .unwrap_or_default();
    match handlers::admitted_terminal_recovery_event(state, pane_id, after_sequence).await {
        Ok(recovered) => Ok(recovered.map(|(event, storage)| (Arc::new(event), storage))),
        Err(error) => Err(format!("pane {pane_id:?}: {error}")),
    }
}

async fn write_queued_server_event<W>(
    frame_writer: &mut FrameWriter<W>,
    queued: QueuedServerEvent,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) -> Result<(), ilium_ipc::IpcError>
where
    W: AsyncWrite + Unpin,
{
    let QueuedServerEvent {
        event,
        producer_storage,
    } = queued;
    write_server_event_with_storage(
        frame_writer,
        event,
        producer_storage,
        delivered_terminal_sequences,
        state,
    )
    .await
}

async fn write_server_event_with_storage<W, E>(
    frame_writer: &mut FrameWriter<W>,
    event: E,
    producer_storage: Option<Arc<ilium_execution::StorageAdmission>>,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) -> Result<(), ilium_ipc::IpcError>
where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>>,
{
    write_server_event_admitted(
        frame_writer,
        event.into(),
        producer_storage,
        delivered_terminal_sequences,
        state,
    )
    .await
}

/// Rebuilds a lagging attached client's render cache from the current server
/// authority. This deliberately does not include `InitialStateSyncComplete`:
/// that event is an attach-only trigger boundary, whereas a replay repair
/// must be transparent to automatic action routing.
async fn write_resynchronization<W>(
    frame_writer: &mut FrameWriter<W>,
    state: &ServerState,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    terminal_stream_selection: &TerminalStreamSelection,
    mut direct_rx: Option<&mut DirectEventReceiver>,
) -> bool
where
    W: AsyncWrite + Unpin,
{
    let no_visible_panes = HashSet::new();
    // Queued direct replies retain storage until this writer flushes them.
    // Admission must not wait for that storage while preventing its owner
    // from draining the queue. Cancel and rebuild the candidate after a
    // direct reply so its terminal watermarks remain current.
    let batch = loop {
        let next = {
            let candidate = handlers::admitted_resynchronization_events(
                state,
                delivered_terminal_sequences,
                match terminal_stream_selection {
                    TerminalStreamSelection::All => None,
                    TerminalStreamSelection::Visible(panes) => Some(panes),
                    TerminalStreamSelection::None => Some(&no_visible_panes),
                },
            );
            tokio::pin!(candidate);
            tokio::select! {
                result = &mut candidate => break result,
                queued = async {
                    match &mut direct_rx {
                        Some(receiver) => receiver.recv_queued().await,
                        None => std::future::pending().await,
                    }
                } => queued,
            }
        };
        let Some(queued) = next else { return false };
        if let Err(error) = write_queued_server_event(
            frame_writer,
            queued,
            delivered_terminal_sequences,
            Some(state),
        )
        .await
        {
            tracing::warn!(%error, "connection write failed while admitting lag resynchronization");
            return false;
        }
    };
    let (events, producer_storage) = match batch {
        Ok(batch) => batch,
        Err(error) => {
            tracing::warn!(%error, "terminal output admission failed during lag resynchronization");
            return false;
        }
    };
    for event in events {
        if !should_forward_terminal_event(&event, terminal_stream_selection) {
            continue;
        }
        let result = if matches!(
            event,
            ServerEvent::ScreenUpdate { .. }
                | ServerEvent::TerminalReplay { .. }
                | ServerEvent::TerminalSnapshot { .. }
        ) {
            write_server_event_with_storage(
                frame_writer,
                event,
                producer_storage.clone(),
                delivered_terminal_sequences,
                Some(state),
            )
            .await
        } else {
            write_server_event(
                frame_writer,
                event,
                delivered_terminal_sequences,
                Some(state),
            )
            .await
        };
        if let Err(error) = result {
            tracing::warn!(
                "connection write failed during lag resynchronization, closing: {error}"
            );
            return false;
        }
    }
    true
}

/// Applies one complete right-panel subscription at the writer, which is the
/// only task allowed to advance this connection's delivery watermarks. Each
/// selected pane is repaired through the current journal sequence before
/// queued live frames resume; duplicate queued prefixes are then discarded by
/// the existing watermark checks.
#[allow(clippy::too_many_arguments)] // Writer-owned delivery watermarks and stream-control state remain explicit.
async fn apply_visible_pane_selection<W>(
    frame_writer: &mut FrameWriter<W>,
    state: &ServerState,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    terminal_stream_selection: &mut TerminalStreamSelection,
    pane_ids: Vec<ilium_core::NodeId>,
    applied: oneshot::Sender<()>,
    stream_control_rx: &mut mpsc::Receiver<StreamControlCommand>,
    pending_stream_control: &mut Option<StreamControlCommand>,
    is_stream_control_open: &mut bool,
) -> bool
where
    W: AsyncWrite + Unpin,
{
    let mut applied_controls = vec![applied];
    let mut next_selection = Some(pane_ids);
    'selection: while let Some(pane_ids) = next_selection.take() {
        let ordered_pane_ids = ordered_visible_pane_ids(pane_ids);
        let visible_pane_ids: HashSet<_> = ordered_pane_ids.iter().copied().collect();
        *terminal_stream_selection = TerminalStreamSelection::Visible(visible_pane_ids);
        tracing::info!(panes = ?ordered_pane_ids, "applying visible pane selection");
        let activity_revisions: HashMap<_, _> = {
            let tree = state.tree.read().await;
            ordered_pane_ids
                .iter()
                .filter_map(|pane_id| {
                    tree.get(*pane_id)
                        .map(|node| (*pane_id, node.activity_revision))
                })
                .collect()
        };
        let mut target_sequences = HashMap::new();
        for pane_id in &ordered_pane_ids {
            if let Some(activity_revision) = activity_revisions.get(pane_id) {
                let activity_event = ServerEvent::NodeActivityChanged {
                    node_id: *pane_id,
                    activity_revision: *activity_revision,
                };
                if let Err(error) = write_server_event(
                    frame_writer,
                    activity_event,
                    delivered_terminal_sequences,
                    Some(state),
                )
                .await
                {
                    tracing::warn!(
                        "connection write failed during activity synchronization: {error}"
                    );
                    for applied in applied_controls {
                        let _ = applied.send(());
                    }
                    return false;
                }
            }
            match handlers::terminal_output_sequence(state, *pane_id).await {
                Ok(Some(sequence)) => {
                    target_sequences.insert(*pane_id, sequence);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(pane_id = ?pane_id, %error, "terminal sequence capture failed; closing connection without advancing delivery");
                    for applied in applied_controls {
                        let _ = applied.send(());
                    }
                    return false;
                }
            }
        }

        // Publish each visible screen before waiting for any replay storage.
        // Otherwise one pane's blocked history hides every later split pane.
        // A preview never advances the ordered history watermark.
        for pane_id in &ordered_pane_ids {
            let Some(target_sequence) = target_sequences.get(pane_id) else {
                continue;
            };
            if delivered_terminal_sequences
                .get(pane_id)
                .is_some_and(|sequence| sequence >= target_sequence)
            {
                continue;
            }
            if let Some(preview) = handlers::terminal_screen_preview(state, *pane_id).await {
                if let Err(error) = write_server_event(
                    frame_writer,
                    preview,
                    delivered_terminal_sequences,
                    Some(state),
                )
                .await
                {
                    tracing::warn!("connection write failed during pane preview: {error}");
                    for applied in applied_controls {
                        let _ = applied.send(());
                    }
                    return false;
                }
            }
        }

        // Send one bounded frame per visible pane per round. A newer
        // selection can replace this replay while it waits for admission;
        // once a frame write begins, it always finishes before cancellation.
        let mut pending_panes: Vec<_> = ordered_pane_ids
            .iter()
            .copied()
            .filter(|pane_id| target_sequences.contains_key(pane_id))
            .collect();
        while !pending_panes.is_empty() {
            let mut next_round = Vec::with_capacity(pending_panes.len());
            for pane_id in pending_panes {
                let after_sequence = delivered_terminal_sequences
                    .get(&pane_id)
                    .copied()
                    .unwrap_or_default();
                let Some(target_sequence) = target_sequences.get(&pane_id).copied() else {
                    continue;
                };
                if delivered_terminal_sequences.contains_key(&pane_id)
                    && after_sequence >= target_sequence
                {
                    continue;
                }
                let admitted = wait_for_visible_recovery_prefix(
                    handlers::admitted_terminal_recovery_prefix(
                        state,
                        pane_id,
                        after_sequence,
                        target_sequence,
                    ),
                    stream_control_rx,
                    pending_stream_control,
                    is_stream_control_open,
                )
                .await;
                let admitted = match admitted {
                    VisibleRecoveryWait::Prefix(Ok(admitted)) => admitted,
                    VisibleRecoveryWait::Prefix(Err(error)) => {
                        tracing::warn!(%error, pane_id = ?pane_id, "pane subscription output admission failed");
                        for applied in applied_controls {
                            let _ = applied.send(());
                        }
                        return false;
                    }
                    VisibleRecoveryWait::Superseded { pane_ids, applied } => {
                        applied_controls.push(applied);
                        next_selection = Some(pane_ids);
                        break;
                    }
                };
                let Some((event, producer_storage)) = admitted else {
                    tracing::warn!(pane_id = ?pane_id, after_sequence, target_sequence, "pane subscription replay ended before its captured sequence");
                    for applied in applied_controls {
                        let _ = applied.send(());
                    }
                    return false;
                };
                let result = write_server_event_with_storage(
                    frame_writer,
                    event,
                    producer_storage,
                    delivered_terminal_sequences,
                    Some(state),
                )
                .await;
                if let Err(error) = result {
                    tracing::warn!("connection write failed during pane subscription: {error}");
                    for applied in applied_controls {
                        let _ = applied.send(());
                    }
                    return false;
                }
                if delivered_terminal_sequences
                    .get(&pane_id)
                    .copied()
                    .unwrap_or_default()
                    < target_sequence
                {
                    next_round.push(pane_id);
                }
            }
            if next_selection.is_some() {
                continue 'selection;
            }
            pending_panes = next_round;
        }
        tracing::info!(panes = ?ordered_pane_ids, "applied visible pane selection");
    }
    for applied in applied_controls {
        let _ = applied.send(());
    }
    true
}

fn ordered_visible_pane_ids(pane_ids: Vec<ilium_core::NodeId>) -> Vec<ilium_core::NodeId> {
    let mut seen = HashSet::with_capacity(MAX_VISIBLE_TERMINAL_SUBSCRIPTIONS);
    pane_ids
        .into_iter()
        .filter(|pane_id| seen.insert(*pane_id))
        .take(MAX_VISIBLE_TERMINAL_SUBSCRIPTIONS)
        .collect()
}

fn should_forward_terminal_event(
    event: &ServerEvent,
    terminal_stream_selection: &TerminalStreamSelection,
) -> bool {
    match event {
        ServerEvent::ScreenUpdate { pane_id, .. }
        | ServerEvent::TerminalReplay { pane_id, .. }
        | ServerEvent::TerminalSnapshot { pane_id, .. } => {
            terminal_stream_selection.includes(*pane_id)
        }
        _ => true,
    }
}

fn codec_client(
    state: Option<&ServerState>,
    is_decoder: bool,
) -> Result<crate::execution::ExecutionClient, ilium_ipc::IpcError> {
    if let Some(owner) = state.and_then(|state| state.execution.get()) {
        return Ok(if is_decoder {
            owner.decoder.clone()
        } else {
            owner.encoder.clone()
        });
    }
    #[cfg(test)]
    {
        Ok(crate::execution::test_codec_client(is_decoder))
    }
    #[cfg(not(test))]
    {
        Err(ilium_ipc::IpcError::Io(std::io::Error::other(
            "server codec execution owner is not initialized",
        )))
    }
}

/// This timer is owned by the existing connection future, not a new task.
/// Its deadline cannot be reset by unrelated worker-completion notifications.
async fn request_stage<T>(
    work: impl Future<Output = T>,
    preparation: &crate::execution::ExecutionClient,
    connection_id: u64,
    stage: &'static str,
    request_name: &'static str,
    frame_bytes: u32,
) -> T {
    tokio::pin!(work);
    let started = tokio::time::Instant::now();
    let mut next_report = started + std::time::Duration::from_secs(2);
    loop {
        tokio::select! {
            result = &mut work => return result,
            () = tokio::time::sleep_until(next_report) => {
                tracing::warn!(connection_id, stage, request_name, frame_bytes,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    tenant = ?preparation.foundation.usage(),
                    process = ?preparation.quota_group().snapshot(),
                    "Ilium request stage is waiting; no completion or mutation rollback is implied");
                next_report = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            }
        }
    }
}

async fn decode_client_request<R: AsyncRead + Unpin>(
    reader: &mut FrameReader<R>,
    preparation: &crate::execution::ExecutionClient,
    connection_id: u64,
) -> Result<ilium_execution::Retained<ClientRequest>, ilium_ipc::IpcError> {
    let length = reader.read_encoded_length().await?;
    // No request has been dispatched yet. Closing a peer whose admission
    // cannot progress is safe here; timing out a mutation handler would not be.
    let admission = preparation.reserve(
        ilium_execution::Lane::Cpu,
        ilium_execution::JobCost {
            input_bytes: reader.encoded_payload_input_bytes(length)?,
            result_bytes: crate::execution::SERVER_DECODER_RESULT_BYTES,
        },
    );
    let reservation = request_stage(
        tokio::time::timeout(std::time::Duration::from_secs(15), admission),
        preparation, connection_id, "decoder_admission", "not_decoded", length,
    ).await.map_err(|_| ilium_ipc::IpcError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("Ilium connection {connection_id}: decoder admission exceeded 15 seconds for {length} frame bytes; request was not dispatched; inspect request-stage quota diagnostics"),
    )))?.map_err(|error| ilium_ipc::IpcError::Io(std::io::Error::other(format!(
        "Ilium connection {connection_id}: decoder admission refused for {length} frame bytes: {error:?}; request was not dispatched"
    ))))?;
    let frame = request_stage(
        reader.read_encoded_payload(length),
        preparation,
        connection_id,
        "frame_body",
        "not_decoded",
        length,
    )
    .await?;
    // Keep captured bytes charged even if cancellation precedes the first
    // CPU poll. Destroy bytes before their retention, on the CPU owner.
    let charged_frame = (frame, reservation.retention());
    let decoded = request_stage(
        preparation.run_reserved(reservation, move |_| {
            let result =
                ilium_ipc::decode_bounded_frame_with_storage::<ClientRequest>(&charged_frame.0);
            drop(charged_frame);
            result
        }),
        preparation,
        connection_id,
        "cpu_decode",
        "not_decoded",
        length,
    )
    .await
    .map_err(|error| ilium_ipc::IpcError::Io(std::io::Error::other(error)))?;
    let bytes = ilium_execution::retained_result_storage_bytes::<ClientRequest>(decoded.view().1)
        .map_err(|error| {
        ilium_ipc::IpcError::Io(std::io::Error::other(format!(
            "Ilium connection {connection_id}: completed request storage sizing refused: {error:?}"
        )))
    })?;
    let mut decoded = decoded.map(|(request, _)| request);
    super::traffic::record_request(decoded.view().variant_name(), length);
    // A complete request needs backing storage, not a decoder job for the
    // duration of a slow handler or attachment barrier. This only subtracts
    // the existing charge; no fresh admission can form a handoff cycle.
    request_stage(async {
        loop {
            match decoded.try_reduce_to_result_storage(bytes) {
                Ok(()) => return Ok(decoded),
                Err(ilium_execution::RejectReason::Busy) => tokio::time::sleep(std::time::Duration::from_millis(1)).await,
                Err(error) => return Err(ilium_ipc::IpcError::Io(std::io::Error::other(format!(
                    "Ilium connection {connection_id}: completed request storage transfer refused: {error:?}"
                )))),
            }
        }
    }, preparation, connection_id, "completed_request_storage", "decoded", length).await
}

fn output_client(
    state: Option<&ServerState>,
    producer_storage: Option<&ilium_execution::StorageAdmission>,
) -> Result<crate::execution::ServerOutput, ilium_ipc::IpcError> {
    if let Some(owner) = state.and_then(|state| state.execution.get()) {
        // Matching limits are not provenance. Only a guard from this exact
        // server's visible-capture root selects protected output headroom.
        return Ok(
            if producer_storage
                .is_some_and(|storage| storage.shares_root(&owner.visible_recovery.quota_group()))
            {
                owner.visible_output.clone()
            } else {
                owner.output.clone()
            },
        );
    }
    #[cfg(test)]
    {
        Ok(crate::execution::test_output_client())
    }
    #[cfg(not(test))]
    {
        Err(ilium_ipc::IpcError::Io(std::io::Error::other(
            "server output storage owner is not initialized",
        )))
    }
}

// One window covers the actual single-event aggregate encoder input ceiling,
// the maximum complete wire allocation, and their owned metadata. This keeps
// the original retained-input contract, including sparse allocations >128 MiB.
const SERVER_EVENT_PREPARATION_BYTES: usize = crate::execution::SERVER_ENCODER_MAX_INPUT_BYTES
    + ilium_ipc::MAX_FRAME_LEN as usize
    + std::mem::size_of::<StoredServerEvent>()
    + std::mem::size_of::<ilium_execution::StorageAdmission>()
    + 2 * std::mem::size_of::<usize>();

pub(crate) const SERVER_EVENT_RETIREMENT_BYTES: usize =
    match ilium_execution::retirement_storage_bytes::<StoredServerEvent>(std::mem::size_of::<
        StoredServerEvent,
    >()) {
        Some(bytes) => match bytes.checked_mul(ilium_execution::RETIREMENT_SLOTS) {
            Some(bytes) => bytes,
            None => panic!("fixed server output metadata declaration overflow"),
        },
        None => panic!("fixed server output metadata layout overflow"),
    };

/// The SAME event allocation enters this envelope before CPU publication. Its
/// optional frame is populated exactly once by that CPU callback. Retirement
/// metadata has guaranteed capacity within the process ceiling. A private
/// output window is acquired before encoder credit and stays with the exact
/// originals through physical CPU destruction. Queued producer storage never
/// pays for a second writer allocation and cannot block this writer's drain.
struct StoredServerEvent {
    frame: Option<ilium_ipc::EncodedFrame>,
    event: Arc<ServerEvent>,
    storage_bytes: usize,
    #[cfg(test)]
    drop_notice: Option<encoded_storage_tests::OriginalDropNotice>,
    // Field order: original frame/event (and the test notice) die before every
    // backing lease, including when cancellation queues this envelope on CPU.
    _producer_storage: Option<Arc<ilium_execution::StorageAdmission>>,
    output_storage: Option<ilium_execution::StorageAdmission>,
}

#[cfg(test)]
impl Drop for StoredServerEvent {
    fn drop(&mut self) {
        if let Some(notice) = &mut self.drop_notice {
            notice.before_original_drop(&self.event, self.frame.as_ref());
        }
        // Fields drop in order: the notice runs AFTER the actual frame/event
        // destructors, while RetirementEnvelope still owns all their guards.
    }
}

/// A terminal refusal before attachment returns the original, not its string
/// representation. Existing connection exits discard it explicitly by dropping
/// this error. Producer-owned retry/cancellation custody is still required:
/// these raw input allocations precede this function's admission boundary.
pub(crate) struct ServerEventAdmissionRefusal {
    pub(crate) reason: ilium_execution::RejectReason,
    pub(crate) original: ServerEvent,
}
impl std::fmt::Debug for ServerEventAdmissionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerEventAdmissionRefusal")
            .field("reason", &self.reason)
            .field("original_kind", &std::mem::discriminant(&self.original))
            .finish_non_exhaustive()
    }
}
impl std::fmt::Display for ServerEventAdmissionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "server event admission refused: {:?}; exact original returned without delivery",
            self.reason,
        )
    }
}
impl std::error::Error for ServerEventAdmissionRefusal {}

fn unadmitted_server_event(
    reason: ilium_execution::RejectReason,
    original: Arc<ServerEvent>,
) -> ilium_ipc::IpcError {
    // io::Error retains this typed source. A producer can recover the exact
    // event by consuming/downcasting it; no original is replaced by a String.
    ilium_ipc::IpcError::Io(std::io::Error::other(ServerEventAdmissionRefusal {
        reason,
        original: Arc::try_unwrap(original).unwrap_or_else(|event| (*event).clone()),
    }))
}

async fn write_server_event<W, E>(
    frame_writer: &mut FrameWriter<W>,
    event: E,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) -> Result<(), ilium_ipc::IpcError>
where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>>,
{
    write_server_event_admitted(
        frame_writer,
        event.into(),
        None,
        delivered_terminal_sequences,
        state,
    )
    .await
}

async fn write_server_event_admitted<W>(
    frame_writer: &mut FrameWriter<W>,
    mut event: Arc<ServerEvent>,
    producer_storage: Option<Arc<ilium_execution::StorageAdmission>>,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) -> Result<(), ilium_ipc::IpcError>
where
    W: AsyncWrite + Unpin,
{
    // Authority replacement is still raw-input preparation. Producers must arrange
    // producer custody for the displaced value and for snapshot cancellation.
    if matches!(event.as_ref(), ServerEvent::TextTriggersChanged { .. }) {
        let authority = state.ok_or_else(|| {
            ilium_ipc::IpcError::Io(std::io::Error::other(
                "Text Trigger output requires server authority",
            ))
        })?;
        event = Arc::new(crate::text_trigger_config::snapshot(authority).await);
    }
    if matches!(event.as_ref(), ServerEvent::BlockingErrorsSnapshot { .. }) {
        let authority = state.ok_or_else(|| {
            ilium_ipc::IpcError::Io(std::io::Error::other(
                "Blocking error output requires server authority",
            ))
        })?;
        // Attach/lag repair and older queued live events all use the same
        // authority fence; a stale event cannot resurrect a recovered error.
        event = Arc::new(ServerEvent::BlockingErrorsSnapshot {
            errors: authority.blocking_errors_snapshot(),
        });
    }
    let preparation = codec_client(state, false)?;
    let output = output_client(state, producer_storage.as_deref())?;
    // This reserve can cover all 64 existing retirement slots at once. It
    // does not create slots: snapshots and output still share the same CPU
    // retirement owner, and QueueFull remains honest physical backpressure.
    let retirement = match output
        .metadata
        .reserve_retirement::<StoredServerEvent>(std::mem::size_of::<StoredServerEvent>())
        .await
    {
        Ok(retirement) => retirement,
        Err(reason) => return Err(unadmitted_server_event(reason, event)),
    };
    #[cfg(test)]
    let drop_notice = encoded_storage_tests::take_original_notice(&event, &preparation, &output);
    let mut stored = retirement.attach(StoredServerEvent {
        frame: None,
        event,
        storage_bytes: 0,
        #[cfg(test)]
        drop_notice,
        _producer_storage: producer_storage,
        output_storage: None,
    });
    // Preserve the original exact input JobCost and its aggregate tenant
    // ceiling. This existing capacity walk is on the coordination runtime;
    // moving all producer sizing off that runtime is a separate latency task.
    // It acquires no encoder credit and serializes no payload or frame bytes.
    let event_bytes = stored.event.retained_bytes();
    let input_bytes = event_bytes
        .checked_add(std::mem::size_of::<StoredServerEvent>())
        .ok_or_else(|| {
            ilium_ipc::IpcError::Io(std::io::Error::other(
                "server event input declaration overflow",
            ))
        })?;
    let encoder_limit = preparation
        .foundation
        .maximum_cpu_job_cost()
        .map_err(|error| {
            ilium_ipc::IpcError::Io(std::io::Error::other(format!(
                "server output encoder capability: {error:?}"
            )))
        })?
        .input_bytes
        .min(crate::execution::SERVER_ENCODER_MAX_INPUT_BYTES);
    if input_bytes > encoder_limit {
        return Err(ilium_ipc::IpcError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "server event exceeds the existing aggregate encoder input ceiling",
        )));
    }
    #[cfg(test)]
    encoded_storage_tests::observe_storage_wait(&stored);
    // The admission turn is fair and cancellation-safe. No encoder debit,
    // CPU job, encoded allocation or socket byte exists while waiting here.
    // Only active writers spend this pool; producer queues/journal cannot
    // hold a lease that this same writer must flush to satisfy this request.
    stored.output_storage = Some(
        output
            .reserve_storage(SERVER_EVENT_PREPARATION_BYTES)
            .await
            .map_err(|error| {
                ilium_ipc::IpcError::Io(std::io::Error::other(format!(
                    "server output preparation storage admission: {error:?}"
                )))
            })?,
    );
    let reservation = preparation
        .reserve(
            ilium_execution::Lane::Cpu,
            ilium_execution::JobCost {
                input_bytes,
                result_bytes: crate::execution::SERVER_CODEC_RESULT_BYTES,
            },
        )
        .await
        .map_err(|error| {
            ilium_ipc::IpcError::Io(std::io::Error::other(format!(
                "server output encoder admission: {error:?}"
            )))
        })?;
    // MUST precede submit: rejected publication, NotStarted and an abandoned
    // encoded receipt retain this debit through actual original destruction.
    stored.set_retention(reservation.retention());
    let encoded = preparation
        .run_reserved(reservation, move |_| {
            let frame = ilium_ipc::encode_frame(stored.event.as_ref())?;
            let storage_bytes = event_bytes
                .checked_add(frame.retained_bytes())
                .and_then(|bytes| bytes.checked_add(std::mem::size_of::<StoredServerEvent>()))
                .and_then(|bytes| {
                    bytes.checked_add(std::mem::size_of::<ilium_execution::StorageAdmission>())
                })
                .and_then(|bytes| bytes.checked_add(2 * std::mem::size_of::<usize>()))
                .ok_or_else(|| {
                    ilium_ipc::IpcError::Io(std::io::Error::other(
                        "encoded server event storage size overflow",
                    ))
                })?;
            stored.frame = Some(frame);
            stored.storage_bytes = storage_bytes;
            let resident_bytes = stored.storage_bytes;
            // Shrinking is subtraction-only on this exclusive lease. Retain
            // codec credit until the writer consumes the receipt; a cancelled
            // receipt must still retain the exact originals on the CPU bank.
            stored
                .output_storage
                .as_mut()
                .ok_or_else(|| {
                    ilium_ipc::IpcError::Io(std::io::Error::other(
                        "server output invariant: encoder has no admitted storage window",
                    ))
                })?
                .shrink_to(resident_bytes)
                .map_err(|error| {
                    ilium_ipc::IpcError::Io(std::io::Error::other(format!(
                        "server output window declaration: {error:?}"
                    )))
                })?;
            #[cfg(test)]
            encoded_storage_tests::observe_encoded_original(&stored);
            Ok::<_, ilium_ipc::IpcError>(stored)
        })
        .await
        .map_err(|error| ilium_ipc::IpcError::Io(std::io::Error::other(error)))?;
    let (mut stored, result_retention) = encoded.into_parts();
    drop(result_retention);
    // The private output lease already covers both originals. No byte or
    // retirement admission can occur between releasing encoder credit and
    // the actual flush, so the two finite encoder slots cannot be hostages.
    stored.clear_retention();
    let frame = stored
        .frame
        .as_ref()
        .expect("successful encoder populated its frame");
    frame_writer.write_encoded(frame).await?;
    super::traffic::record(stored.event.variant_name(), frame.payload_len());
    record_delivered_terminal_sequence(delivered_terminal_sequences, &stored.event);
    Ok(())
}

/// Records the newest raw-output sequence represented by a live update or a
/// replay. Both variants establish the same deduplication watermark.
fn record_delivered_terminal_sequence(
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    event: &ServerEvent,
) {
    if let ServerEvent::TreeSnapshot(tree) = event {
        // Node ids are never reused, but one long-lived attachment can still
        // create and close many panes. Prune connection-local watermarks with
        // the same authoritative snapshot that removes their render caches.
        delivered_terminal_sequences
            .retain(|pane_id, _| tree.get(*pane_id).is_some_and(ilium_core::Node::is_pane));
        return;
    }

    let (pane_id, sequence) = match event {
        ServerEvent::ScreenUpdate {
            pane_id, sequence, ..
        } => (*pane_id, *sequence),
        ServerEvent::TerminalReplay {
            pane_id,
            through_sequence,
            ..
        }
        | ServerEvent::TerminalSnapshot {
            pane_id,
            through_sequence,
            ..
        } => (*pane_id, *through_sequence),
        _ => return,
    };
    delivered_terminal_sequences
        .entry(pane_id)
        .and_modify(|delivered| *delivered = (*delivered).max(sequence))
        .or_insert(sequence);
}

/// Returns whether a queued terminal event is wholly covered by a replay or
/// newer live frame already written to this connection.
fn is_redundant_terminal_event(
    event: &ServerEvent,
    delivered_terminal_sequences: &HashMap<ilium_core::NodeId, u64>,
) -> bool {
    let (pane_id, sequence) = match event {
        ServerEvent::ScreenUpdate {
            pane_id, sequence, ..
        } => (*pane_id, *sequence),
        ServerEvent::TerminalReplay {
            pane_id,
            through_sequence,
            ..
        }
        | ServerEvent::TerminalSnapshot {
            pane_id,
            through_sequence,
            ..
        } => (*pane_id, *through_sequence),
        _ => return false,
    };
    delivered_terminal_sequences
        .get(&pane_id)
        .is_some_and(|delivered| sequence <= *delivered)
}

/// Returns whether a live frame starts anywhere other than the next exact
/// pane-local journal sequence already delivered to this connection.
///
/// This catches both gaps and partial overlap after lag recovery. A wholly
/// covered frame is handled separately by [`is_redundant_terminal_event`].
fn screen_update_requires_recovery(
    event: &ServerEvent,
    delivered_terminal_sequences: &HashMap<ilium_core::NodeId, u64>,
) -> bool {
    let ServerEvent::ScreenUpdate {
        pane_id,
        first_sequence,
        ..
    } = event
    else {
        return false;
    };
    let Some(delivered_sequence) = delivered_terminal_sequences.get(pane_id) else {
        return false;
    };
    *first_sequence != delivered_sequence.saturating_add(1)
}

/// Flushes every broadcast event already sitting in `broadcast_rx`'s buffer
/// (non-blocking) to `write_half`, then returns -- used only once the
/// reader loop has ended and no more direct replies or requests are coming,
/// so there is no reason left to keep waiting on *future* broadcasts (see
/// `write_replies`).
///
/// The same per-connection delivery watermarks that guard the live path apply
/// here: after a lag resynchronization, this queue can still hold terminal
/// frames at or below the watermark, and replaying them would duplicate raw
/// bytes in the client's parser in the final state it renders. A
/// non-contiguous frame is dropped rather than resynchronized -- the
/// connection is ending, and applying misordered bytes is strictly worse than
/// omitting a tail the client will never observe settle anyway.
async fn drain_pending_broadcasts<W, E>(
    broadcast_rx: &mut tokio::sync::broadcast::Receiver<E>,
    frame_writer: &mut FrameWriter<W>,
    terminal_stream_selection: &TerminalStreamSelection,
    delivered_terminal_sequences: &mut HashMap<ilium_core::NodeId, u64>,
    state: Option<&ServerState>,
) where
    W: AsyncWrite + Unpin,
    E: Into<Arc<ServerEvent>> + Clone,
{
    // Snapshot the cursor distance, including already-lagged entries. New
    // production cannot extend this closing connection's drain prefix.
    let mut remaining = broadcast_rx.len();
    while remaining > 0 {
        let event = match broadcast_rx.try_recv() {
            Ok(event) => event.into(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(
                    "connection lagged while draining final broadcasts, skipped {skipped} event(s)"
                );
                remaining =
                    remaining.saturating_sub(usize::try_from(skipped).unwrap_or(usize::MAX));
                continue;
            }
            // Empty: nothing left queued. Closed: the whole server is gone.
            // Either way, nothing more to flush.
            Err(_) => return,
        };
        remaining = remaining.saturating_sub(1);
        if !should_forward_terminal_event(&event, terminal_stream_selection) {
            continue;
        }
        if is_redundant_terminal_event(&event, delivered_terminal_sequences)
            || screen_update_requires_recovery(&event, delivered_terminal_sequences)
        {
            continue;
        }
        let event = match normalize_broadcast_terminal_replay(
            event,
            delivered_terminal_sequences,
            state,
        )
        .await
        {
            Ok(Some(event)) => event.0,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(%error, "final broadcast replay recovery failed; closing connection");
                return;
            }
        };
        if let Err(error) =
            write_server_event(frame_writer, event, delivered_terminal_sequences, state).await
        {
            tracing::warn!("connection write failed while draining final broadcasts: {error}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ilium_core::{NodeId, Tree};
    use ilium_ipc::read_frame;
    use tokio::io::duplex;
    use tokio::sync::{broadcast, mpsc, watch};
    use tokio::time::{timeout, Duration};

    use super::*;

    #[tokio::test]
    async fn session_sources_alternate_when_both_are_ready() {
        let mut prefer_broadcast = false;
        for index in 0..20 {
            let selected = select_session_source(
                std::future::ready(1),
                std::future::ready(2),
                prefer_broadcast,
            )
            .await;
            assert_eq!(selected.is_err(), index % 2 == 1);
            prefer_broadcast = selected.is_ok();
        }
        assert_eq!(
            select_session_source(std::future::pending::<i32>(), std::future::ready(2), false)
                .await,
            Err(2)
        );
        assert_eq!(
            select_session_source(std::future::ready(1), std::future::pending::<i32>(), true).await,
            Ok(1)
        );
    }

    #[test]
    fn visible_pane_selection_does_not_block_request_intake() {
        assert!(!stream_control_requires_request_barrier(
            &StreamControl::SetVisiblePanes(vec![NodeId(7)]),
        ));
        assert!(stream_control_requires_request_barrier(
            &StreamControl::StreamAllTerminals,
        ));
        assert!(stream_control_requires_request_barrier(
            &StreamControl::StreamNoTerminals,
        ));
    }

    #[test]
    fn progress_monitor_requests_do_not_need_terminal_streams() {
        let pane_id = NodeId(7);
        let requests = [
            ClientRequest::CheckPaneProgressMonitor {
                request_id: 1,
                pane_id,
                command: "printf '{}'".to_string(),
            },
            ClientRequest::SetPaneProgressMonitor {
                request_id: 2,
                pane_id,
                command: "printf '{}'".to_string(),
                interval_seconds: 10,
            },
            ClientRequest::GetPaneProgressMonitorStatus {
                request_id: 3,
                pane_id,
            },
            ClientRequest::ClearPaneProgressMonitor {
                request_id: 4,
                pane_id,
                expected_monitor_id: Some(9),
            },
            ClientRequest::WaitPaneProgressMonitor {
                request_id: 5,
                pane_id,
                monitor_id: 9,
            },
        ];

        assert!(requests
            .iter()
            .all(progress_monitor_request_does_not_need_terminal_stream));
    }

    #[tokio::test]
    async fn polling_private_handshake_suppresses_session_broadcasts_before_reply() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::state::test_server_state(&directory));
        initialize_fixture_execution(&state);
        let (mut client, server) = tokio::io::duplex(8192);
        let (direct, mut replies) = DirectEventSender::channel(1);
        let (phase, observed_phase) = watch::channel(AttachPhase::Open);
        let (control, _controls) = mpsc::channel(1);
        let task =
            crate::task_guard::AbortOnDropHandle::new(tokio::spawn(read_requests_with_peer(
                state,
                server,
                direct,
                phase,
                control,
                Some(std::process::id()),
            )));
        ilium_ipc::write_frame(
            &mut client,
            &ClientRequest::SubscribePollingEvidence {
                request_id: 91,
                subscription: ilium_ipc::polling::PollingEvidenceSubscription {
                    expected_server_incarnation: "synthetic-unconfigured-server".into(),
                    leader_epoch: "synthetic-unowned-epoch".into(),
                },
            },
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply, ServerEvent::Polling { request_id: 91, .. }));
        assert_eq!(*observed_phase.borrow(), AttachPhase::Monitoring,
            "private polling must suppress ordinary session broadcasts before replying, including rejected admission");
        drop(client);
        task.join().await.unwrap();
    }

    async fn phase_after_progress_status_request(initial: AttachPhase) -> AttachPhase {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::state::test_server_state(&directory));
        initialize_fixture_execution(&state);
        let (mut client, server) = tokio::io::duplex(8192);
        let (direct, mut replies) = DirectEventSender::channel(1);
        let (phase, observed_phase) = watch::channel(initial);
        let (control, mut controls) = mpsc::channel::<StreamControlCommand>(1);
        // Stand in for the writer: the first request's stream selection is a
        // barrier the reader waits on before dispatching the handler.
        let writer = crate::task_guard::AbortOnDropHandle::new(tokio::spawn(async move {
            while let Some(command) = controls.recv().await {
                let _ = command.applied.send(());
            }
        }));
        let task =
            crate::task_guard::AbortOnDropHandle::new(tokio::spawn(read_requests_with_peer(
                state,
                server,
                direct,
                phase,
                control,
                Some(std::process::id()),
            )));
        ilium_ipc::write_frame(
            &mut client,
            &ClientRequest::GetPaneProgressMonitorStatus {
                request_id: 17,
                pane_id: NodeId(4242),
            },
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            reply,
            ServerEvent::ProgressMonitorStatusReported { request_id: 17, .. }
        ));
        let observed = *observed_phase.borrow();
        drop(client);
        task.join().await.unwrap();
        drop(writer);
        observed
    }

    #[tokio::test]
    async fn progress_cli_connection_stops_receiving_session_broadcasts() {
        assert_eq!(
            phase_after_progress_status_request(AttachPhase::Open).await,
            AttachPhase::Monitoring,
            "a never-attached progress CLI must not be sent the session stream"
        );
        assert_eq!(
            phase_after_progress_status_request(AttachPhase::Ready).await,
            AttachPhase::Ready,
            "an attached client keeps its broadcasts when it asks for progress status"
        );
    }

    #[test]
    fn only_cli_direct_reply_requests_fence_session_broadcasts() {
        let pane_id = NodeId(7);
        assert!(is_direct_reply_only_request(
            &ClientRequest::WaitPaneProgressMonitor {
                request_id: 1,
                pane_id,
                monitor_id: 2,
            }
        ));
        assert!(!is_direct_reply_only_request(&ClientRequest::Detach));
        assert!(!is_direct_reply_only_request(
            &ClientRequest::SetVisiblePanes {
                pane_ids: Vec::new()
            }
        ));
    }

    #[tokio::test]
    async fn newer_visible_selection_cancels_waiting_recovery_admission() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropNotice(Arc<AtomicBool>);
        impl Drop for DropNotice {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let admission_dropped = Arc::new(AtomicBool::new(false));
        let admission_guard = DropNotice(Arc::clone(&admission_dropped));
        let (control_tx, mut control_rx) = mpsc::channel(2);
        let (applied_tx, _applied_rx) = oneshot::channel();
        control_tx
            .send(StreamControlCommand {
                control: StreamControl::SetVisiblePanes(vec![NodeId(8)]),
                applied: applied_tx,
            })
            .await
            .expect("writer is still receiving stream controls");
        let mut pending_control = None;
        let mut control_channel_open = true;

        let result = wait_for_visible_recovery_prefix(
            async move {
                let _guard = admission_guard;
                std::future::pending::<()>().await;
            },
            &mut control_rx,
            &mut pending_control,
            &mut control_channel_open,
        )
        .await;

        assert!(matches!(
            result,
            VisibleRecoveryWait::Superseded { pane_ids, .. } if pane_ids == vec![NodeId(8)]
        ));
        assert!(admission_dropped.load(Ordering::SeqCst));
        assert!(pending_control.is_none());
        assert!(control_channel_open);
    }

    #[tokio::test]
    async fn non_visible_stream_control_stays_queued_until_recovery_finishes() {
        let (control_tx, mut control_rx) = mpsc::channel(2);
        let (applied_tx, _applied_rx) = oneshot::channel();
        control_tx
            .send(StreamControlCommand {
                control: StreamControl::StreamNoTerminals,
                applied: applied_tx,
            })
            .await
            .expect("writer is still receiving stream controls");
        let mut pending_control = None;
        let mut control_channel_open = true;

        let result = wait_for_visible_recovery_prefix(
            async { 42 },
            &mut control_rx,
            &mut pending_control,
            &mut control_channel_open,
        )
        .await;

        assert!(matches!(result, VisibleRecoveryWait::Prefix(42)));
        assert!(matches!(
            pending_control.map(|command| command.control),
            Some(StreamControl::StreamNoTerminals)
        ));
        assert!(control_channel_open);
    }

    #[test]
    fn visible_pane_recovery_keeps_client_slot_order_and_deduplicates() {
        assert_eq!(
            ordered_visible_pane_ids(vec![
                NodeId(9),
                NodeId(7),
                NodeId(9),
                NodeId(8),
                NodeId(7),
                NodeId(6),
                NodeId(5),
            ]),
            vec![NodeId(9), NodeId(7), NodeId(8), NodeId(6)],
        );
    }

    /// A live chunk produced during Attach must remain behind the replay
    /// cutover even when it reaches the broadcast receiver first. If it
    /// overtakes replay, `TerminalView::apply_replay` resets the parser and
    /// permanently erases that already-applied newer chunk.
    #[tokio::test]
    async fn live_broadcast_waits_for_complete_attach_replay() {
        let (server_stream, mut client_stream) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        // A normal Attach queues its all-pane subscription before it starts
        // the replay barrier. Model that ordering here: otherwise the
        // writer correctly holds the subscription control while replaying
        // and the already-queued live frame would be filtered as `None`.
        let (attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Open);
        let (stream_control_tx, stream_control_rx) = mpsc::channel(1);
        let (applied_tx, _applied_rx) = oneshot::channel();
        stream_control_tx
            .send(StreamControlCommand {
                control: StreamControl::StreamAllTerminals,
                applied: applied_tx,
            })
            .await
            .unwrap();
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            attach_phase_rx,
            stream_control_rx,
            None,
        ));
        tokio::task::yield_now().await;
        attach_phase_tx.send_replace(AttachPhase::Replaying);

        let live_event = ServerEvent::ScreenUpdate {
            pane_id: NodeId(2),
            first_sequence: 2,
            sequence: 2,
            bytes: b"live-after-replay".to_vec(),
        };
        broadcast_tx.send(live_event.clone()).unwrap();
        // Give the writer an opportunity to observe the broadcast before any
        // direct event exists. The attach barrier, not select timing, must be
        // what holds it back.
        tokio::task::yield_now().await;

        let tree_event = ServerEvent::TreeSnapshot(Tree::new());
        let replay_event = ServerEvent::TerminalReplay {
            pane_id: NodeId(2),
            through_sequence: 1,
            bytes: b"retained-history".to_vec(),
            is_complete: true,
        };
        direct_tx.send(tree_event.clone()).await.unwrap();
        direct_tx.send(replay_event.clone()).await.unwrap();
        attach_phase_tx.send_replace(AttachPhase::Ready);

        let first = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();
        let second = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();
        let third = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(first, tree_event);
        assert_eq!(second, replay_event);
        assert_eq!(third, live_event);

        drop(direct_tx);
        drop(attach_phase_tx);
        drop(broadcast_tx);
        timeout(Duration::from_secs(1), writer)
            .await
            .unwrap()
            .unwrap();
    }

    /// Lifecycle-only clients issue commands before Attach and still need
    /// their resulting broadcasts. The replay barrier must not turn the
    /// connection's initial open phase into an implicit Attach requirement.
    #[tokio::test]
    async fn broadcast_before_attach_is_forwarded() {
        let (server_stream, mut client_stream) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(8);
        let (_direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (_attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Open);
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            attach_phase_rx,
            mpsc::channel(1).1,
            None,
        ));

        let tree_event = ServerEvent::TreeSnapshot(Tree::new());
        broadcast_tx.send(tree_event.clone()).unwrap();

        let received = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, tree_event);

        writer.abort();
    }

    #[tokio::test]
    async fn monitoring_only_connection_sends_direct_pages_without_tree_broadcasts() {
        let (server_stream, mut client_stream) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (_attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Monitoring);
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            attach_phase_rx,
            mpsc::channel(1).1,
            None,
        ));
        broadcast_tx
            .send(ServerEvent::TreeSnapshot(Tree::new()))
            .unwrap();
        let page = ServerEvent::MonitoringEvents {
            request_id: 17,
            result: Ok("quiet\n".into()),
        };
        direct_tx.send(page.clone()).await.unwrap();
        let received = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, page);
        assert!(timeout(
            Duration::from_millis(100),
            read_frame::<ServerEvent, _>(&mut client_stream)
        )
        .await
        .is_err());
        writer.abort();
    }

    /// A raw PTY frame is not useful until an interactive client has named a
    /// visible terminal. Starting disconnected from terminal output prevents
    /// a busy many-pane session from recreating every hidden parser during
    /// the attach handshake.
    #[tokio::test]
    async fn terminal_broadcast_before_subscription_is_not_forwarded() {
        let (server_stream, mut client_stream) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(8);
        let (_direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (_attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Open);
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            attach_phase_rx,
            mpsc::channel(1).1,
            None,
        ));

        broadcast_tx
            .send(ServerEvent::ScreenUpdate {
                pane_id: NodeId(2),
                first_sequence: 1,
                sequence: 1,
                bytes: b"hidden-before-subscription".to_vec(),
            })
            .unwrap();
        assert!(timeout(
            Duration::from_millis(50),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .is_err());

        let tree_event = ServerEvent::TreeSnapshot(Tree::new());
        broadcast_tx.send(tree_event.clone()).unwrap();
        let received = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, tree_event);

        writer.abort();
    }

    #[tokio::test]
    async fn broadcast_lag_rebuilds_state_without_retriggering_startup() {
        let directory = tempfile::tempdir().expect("tempdir");
        let (sound_requests, sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "lag-repair".to_string(),
            session_cwd: directory.path().to_path_buf(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("lag-repair.snapshot.json"),
            socket_path: directory.path().join("test.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        initialize_fixture_execution(&state);
        let (server_stream, mut client_stream) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(1);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (attach_phase_tx, attach_phase_rx) = watch::channel(AttachPhase::Ready);
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            attach_phase_rx,
            mpsc::channel(1).1,
            Some(Arc::clone(&state)),
        ));

        for sequence in 1..=3 {
            broadcast_tx
                .send(ServerEvent::ScreenUpdate {
                    pane_id: NodeId(9),
                    first_sequence: sequence,
                    sequence,
                    bytes: vec![sequence as u8],
                })
                .expect("writer is subscribed before broadcasts begin");
        }

        let repaired = timeout(
            Duration::from_secs(1),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("lag repair did not write a state snapshot")
        .expect("read repaired state event");
        assert!(matches!(repaired, ServerEvent::PaneStateSnapshot { .. }));
        assert!(
            !handlers::initial_state_events(&state, false, true)
                .await
                .contains(&ServerEvent::InitialStateSyncComplete),
            "a lag repair must not create another startup trigger boundary"
        );

        drop(direct_tx);
        drop(attach_phase_tx);
        drop(broadcast_tx);
        sound_task.abort();
        timeout(Duration::from_secs(1), writer)
            .await
            .expect("writer did not stop")
            .expect("writer task panicked");
    }

    #[test]
    fn delivered_replay_suppresses_only_covered_terminal_events() {
        let pane_id = NodeId(9);
        let mut delivered = HashMap::new();
        let replay = ServerEvent::TerminalReplay {
            pane_id,
            through_sequence: 7,
            bytes: b"replay".to_vec(),
            is_complete: true,
        };
        record_delivered_terminal_sequence(&mut delivered, &replay);

        assert!(is_redundant_terminal_event(
            &ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 7,
                sequence: 7,
                bytes: b"duplicate".to_vec(),
            },
            &delivered,
        ));
        assert!(!is_redundant_terminal_event(
            &ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 8,
                sequence: 8,
                bytes: b"new".to_vec(),
            },
            &delivered,
        ));
        assert!(!is_redundant_terminal_event(
            &ServerEvent::TreeSnapshot(Tree::new()),
            &delivered,
        ));

        record_delivered_terminal_sequence(&mut delivered, &ServerEvent::TreeSnapshot(Tree::new()));
        assert!(delivered.is_empty());
    }

    #[tokio::test]
    async fn broadcast_replay_for_closed_pane_is_not_sent_to_a_new_parser() {
        let directory = tempfile::tempdir().expect("tempdir");
        let (sound_requests, sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = ServerState::new(crate::state::ServerStateOptions {
            session_name: "closed-replay".to_string(),
            session_cwd: directory.path().to_path_buf(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("closed-replay.snapshot.json"),
            socket_path: directory.path().join("test.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        });
        let replay = ServerEvent::TerminalReplay {
            pane_id: NodeId(9),
            through_sequence: 8,
            bytes: b"stale journal".to_vec(),
            is_complete: true,
        };
        let delivered = HashMap::from([(NodeId(9), 7)]);
        assert!(
            normalize_broadcast_terminal_replay(replay.clone(), &delivered, Some(&state))
                .await
                .expect("a closed pane needs no recovery")
                .is_none(),
            "a stale broadcast replay must not reach a parser after pane closure"
        );
        let normalized = normalize_broadcast_terminal_replay(replay.clone(), &delivered, None)
            .await
            .expect("isolated writer tests have no recovery errors");
        assert!(
            matches!(normalized, Some((event, None)) if event.as_ref() == &replay),
            "isolated writer tests without authority retain their supplied event"
        );
        sound_task.abort();
    }

    // The pane command is a POSIX shell script (`printf`, `read`, `;`), which
    // the Windows `cmd.exe` pane shell cannot run.
    #[cfg(unix)]
    #[tokio::test]
    async fn live_pane_broadcast_replay_sends_only_missing_bytes_and_attach_stays_full() {
        let directory = tempfile::tempdir().expect("private directory");
        let (sound_requests, sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "live-replay-normalization".to_string(),
            // Pane launch admission only accepts a canonical directory, and
            // macOS temporary directories live behind /var -> /private/var.
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("test.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        initialize_fixture_execution(&state);
        let group_id = state
            .tree
            .write()
            .await
            .add_group(ilium_core::ROOT_ID, "writer test")
            .expect("root accepts a group");
        let (request_tx, _request_rx) = DirectEventSender::channel(128);
        // Each `read` blocks the owned command until this test sends input.
        // This provides two stable, real PTY journal boundaries without a
        // timing-based flood or a synthetic journal mutation.
        assert!(
            !handlers::handle_request(
                &state,
                ClientRequest::NewPane {
                    request_id: 0,
                    parent_group: group_id,
                    kind: ilium_ipc::NewPaneKind::Command(
                        "printf 'writer-prefix\\n'; read phase; printf 'writer-tail\\n'; read hold"
                            .to_string(),
                    ),
                    working_directory: ilium_ipc::NewPaneWorkingDirectory::ProjectRoot,
                },
                &request_tx,
            )
            .await
        );
        let pane_id = {
            let panes = state.panes.read().await;
            assert_eq!(panes.len(), 1, "fixture must own exactly one live pane");
            *panes.keys().next().expect("registered terminal pane")
        };
        let (prefix_sequence, prefix_bytes) = timeout(Duration::from_secs(5), async {
            loop {
                // Attach now sends a screen snapshot, so the full raw journal
                // this test frames by hand comes from recovery after zero.
                let replay = match handlers::terminal_recovery_event(&state, pane_id, 0).await {
                    Some(ServerEvent::ScreenUpdate {
                        sequence, bytes, ..
                    }) => Some((sequence, bytes)),
                    Some(ServerEvent::TerminalReplay {
                        through_sequence,
                        bytes,
                        ..
                    }) => Some((through_sequence, bytes)),
                    _ => None,
                };
                if let Some((through_sequence, bytes)) = replay {
                    if bytes
                        .windows(b"writer-prefix\r\n".len())
                        .any(|window| window == b"writer-prefix\r\n")
                    {
                        break (through_sequence, bytes);
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first owned PTY output did not arrive");
        assert!(prefix_sequence > 0);

        assert!(
            !handlers::handle_request(
                &state,
                ClientRequest::KeyInput {
                    pane_id,
                    bytes: b"continue\n".to_vec(),
                    submission: None,
                },
                &request_tx,
            )
            .await
        );
        let (full_sequence, full_bytes, missing_tail) = timeout(Duration::from_secs(5), async {
            loop {
                // Attach now sends a screen snapshot, so the full raw journal
                // this test frames by hand comes from recovery after zero.
                let replay = match handlers::terminal_recovery_event(&state, pane_id, 0).await {
                    Some(ServerEvent::ScreenUpdate {
                        sequence, bytes, ..
                    }) => Some((sequence, bytes)),
                    Some(ServerEvent::TerminalReplay {
                        through_sequence,
                        bytes,
                        ..
                    }) => Some((through_sequence, bytes)),
                    _ => None,
                };
                if let Some((through_sequence, bytes)) = replay {
                    if through_sequence > prefix_sequence
                        && bytes
                            .windows(b"writer-tail\r\n".len())
                            .any(|window| window == b"writer-tail\r\n")
                    {
                        if let Some(ServerEvent::ScreenUpdate {
                            first_sequence,
                            sequence,
                            bytes: tail,
                            ..
                        }) = handlers::terminal_recovery_event(&state, pane_id, prefix_sequence)
                            .await
                        {
                            let mut joined = prefix_bytes.clone();
                            joined.extend_from_slice(&tail);
                            if first_sequence == prefix_sequence + 1
                                && sequence == through_sequence
                                && joined == bytes
                            {
                                break (through_sequence, bytes, tail);
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("second owned PTY output did not form a contiguous tail");
        assert!(!missing_tail.is_empty());

        let (server_stream, mut client_stream) = duplex(64 * 1024);
        let (broadcast_tx, broadcast_rx) = broadcast::channel(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (phase_tx, phase_rx) = watch::channel(AttachPhase::Replaying);
        let (control_tx, control_rx) = mpsc::channel(1);
        let (applied_tx, applied_rx) = oneshot::channel();
        control_tx
            .send(StreamControlCommand {
                control: StreamControl::StreamAllTerminals,
                applied: applied_tx,
            })
            .await
            .expect("queue all-terminal selection");
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            phase_rx,
            control_rx,
            Some(Arc::clone(&state)),
        ));
        let direct_prefix = ServerEvent::TerminalReplay {
            pane_id,
            through_sequence: prefix_sequence,
            bytes: prefix_bytes.clone(),
            is_complete: true,
        };
        direct_tx
            .send(direct_prefix.clone())
            .await
            .expect("direct replay");
        let first = timeout(
            Duration::from_secs(5),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("direct prefix timed out")
        .expect("direct prefix frame");
        assert_eq!(first, direct_prefix);
        phase_tx.send_replace(AttachPhase::Ready);
        timeout(Duration::from_secs(5), applied_rx)
            .await
            .expect("terminal selection timed out")
            .expect("terminal selection not applied");

        let full_replay = ServerEvent::TerminalReplay {
            pane_id,
            through_sequence: full_sequence,
            bytes: full_bytes.clone(),
            is_complete: true,
        };
        broadcast_tx
            .send(full_replay.clone())
            .expect("broadcast replay");
        let second = timeout(
            Duration::from_secs(5),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("missing tail timed out")
        .expect("missing tail frame");
        assert_eq!(
            second,
            ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: prefix_sequence + 1,
                sequence: full_sequence,
                bytes: missing_tail.clone(),
            },
            "broadcast recovery must append only the missing raw bytes"
        );
        let mut combined = prefix_bytes;
        combined.extend_from_slice(&missing_tail);
        assert_eq!(
            combined, full_bytes,
            "the delivered raw stream changed byte order or count"
        );

        // An old replay through the already-delivered sequence must vanish,
        // while later metadata still crosses the same ordered writer.
        broadcast_tx
            .send(full_replay.clone())
            .expect("duplicate replay");
        let marker = ServerEvent::Error {
            message: "after-tail".to_string(),
        };
        broadcast_tx.send(marker.clone()).expect("metadata marker");
        let next = timeout(
            Duration::from_secs(5),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("metadata after redundant replay timed out")
        .expect("metadata after redundant replay frame");
        assert_eq!(next, marker);

        // A new Attach intentionally resets from a full direct replay. Only
        // broadcasts are normalized by the connection writer.
        phase_tx.send_replace(AttachPhase::Replaying);
        direct_tx
            .send(full_replay.clone())
            .await
            .expect("new attach replay");
        let attached = timeout(
            Duration::from_secs(5),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("full attach replay timed out")
        .expect("full attach replay frame");
        assert_eq!(attached, full_replay);
        phase_tx.send_replace(AttachPhase::Ready);
        broadcast_tx
            .send(full_replay)
            .expect("up-to-date broadcast replay");
        let final_marker = ServerEvent::Error {
            message: "after-attach".to_string(),
        };
        broadcast_tx
            .send(final_marker.clone())
            .expect("final metadata marker");
        let next = timeout(
            Duration::from_secs(5),
            read_frame::<ServerEvent, _>(&mut client_stream),
        )
        .await
        .expect("metadata after up-to-date replay timed out")
        .expect("metadata after up-to-date replay frame");
        assert_eq!(next, final_marker);

        drop(direct_tx);
        drop(phase_tx);
        drop(broadcast_tx);
        drop(control_tx);
        timeout(Duration::from_secs(5), writer)
            .await
            .expect("writer did not stop")
            .expect("writer task panicked");
        assert!(
            !handlers::handle_request(&state, ClientRequest::ClosePane { pane_id }, &request_tx,)
                .await
        );
        sound_task.abort();
    }

    #[test]
    fn partial_overlap_and_gaps_require_journal_recovery() {
        let pane_id = NodeId(9);
        let delivered = HashMap::from([(pane_id, 7)]);

        assert!(screen_update_requires_recovery(
            &ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 6,
                sequence: 8,
                bytes: b"overlap-and-new-suffix".to_vec(),
            },
            &delivered,
        ));
        assert!(screen_update_requires_recovery(
            &ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 9,
                sequence: 9,
                bytes: b"gap".to_vec(),
            },
            &delivered,
        ));
        assert!(!screen_update_requires_recovery(
            &ServerEvent::ScreenUpdate {
                pane_id,
                first_sequence: 8,
                sequence: 9,
                bytes: b"contiguous-merged-frame".to_vec(),
            },
            &delivered,
        ));
    }
}

#[cfg(test)]
mod text_trigger_writer_tests {
    use super::*;
    use ilium_ipc::{TextTrigger, TextTriggerSettings};
    use tokio::io::{duplex, AsyncReadExt};
    use tokio::time::{timeout, Duration};
    const WAIT: Duration = Duration::from_secs(5);
    struct Task<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for Task<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    impl<T> Task<T> {
        async fn joined(&mut self) -> T {
            timeout(WAIT, &mut self.0)
                .await
                .expect("owned task timed out")
                .expect("owned task panicked")
        }
    }
    fn rules(message: &str) -> TextTriggerSettings {
        TextTriggerSettings {
            triggers: vec![TextTrigger {
                id: "stable".to_owned(),
                regexp: "ready$".to_owned(),
                message: message.to_owned(),
                ..TextTrigger::default()
            }],
        }
    }
    fn state_at(directory: &std::path::Path) -> (Arc<ServerState>, Task<()>) {
        let (sound_requests, sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "trigger-writer".to_owned(),
            session_cwd: directory.to_path_buf(),
            home_dir: directory.to_path_buf(),
            snapshot_path: directory.join("snapshot.json"),
            socket_path: directory.join("unused.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: false,
        }));
        initialize_fixture_execution(&state);
        (state, Task(sound_task))
    }

    // Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn attach_seed_does_not_wait_for_locked_resource_catalog() {
        let root = std::env::var_os("ILIUM_RESOURCE_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/data/ilium-resource-queue-tests"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".scratch-reaper"), b"").unwrap();
        let directory = tempfile::tempdir_in(root).unwrap();
        let (state, _sounds) = state_at(directory.path());
        assert!(state
            .resources
            .set(crate::resources::ResourceService::new(
                directory.path().join("catalog.json")
            ))
            .is_ok());
        let catalog_lock = crate::resources::hold_catalog_access_for_test(&state).await;
        let (client, server) = duplex(16384);
        let (replies, mut events) = DirectEventSender::channel(64);
        let (phase, _phase_receiver) = watch::channel(AttachPhase::Ready);
        let (controls, mut control_events) = mpsc::channel::<StreamControlCommand>(8);
        let _control_task = Task(tokio::spawn(async move {
            while let Some(control) = control_events.recv().await {
                let _ = control.applied.send(());
            }
        }));
        let mut reader = Task(tokio::spawn(read_requests(
            state.clone(),
            server,
            replies,
            phase,
            controls,
        )));
        let mut requests = FrameWriter::new(client);
        requests
            .write(&ClientRequest::AttachInteractive {
                session: state.session_name.clone(),
                hello: Default::default(),
            })
            .await
            .unwrap();
        timeout(WAIT, async {
            loop {
                if matches!(
                    events.recv().await,
                    Some(ServerEvent::InitialStateSyncComplete)
                ) {
                    break;
                }
            }
        })
        .await
        .expect("attach seed must not wait for resource catalog");
        drop(catalog_lock);
        timeout(WAIT, async {
            loop {
                match events.recv().await {
                    Some(ServerEvent::ResourceSnapshot { .. }) => break,
                    Some(ServerEvent::ResourceObservationFailed { message }) => {
                        panic!("catalog observation failed: {message}")
                    }
                    Some(_) => {}
                    None => panic!("connection closed before resource snapshot"),
                }
            }
        })
        .await
        .expect("resource snapshot must arrive after catalog access is released");
        drop(requests);
        reader.joined().await;
    }

    // Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn attach_retries_resource_snapshot_after_shared_catalog_contention() {
        let root = std::env::var_os("ILIUM_RESOURCE_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/data/ilium-resource-queue-tests"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".scratch-reaper"), b"").unwrap();
        let directory = tempfile::tempdir_in(root).unwrap();
        let path = directory.path().join("catalog.json");
        let (state, _sounds) = state_at(directory.path());
        assert!(state
            .resources
            .set(crate::resources::ResourceService::new(path.clone()))
            .is_ok());
        let lock = ilium_platform::resource_fs::ResourceLedgerFile::try_lock(&path)
            .unwrap()
            .unwrap();
        let (client, server) = duplex(16384);
        let (replies, mut events) = DirectEventSender::channel(64);
        let (phase, _phase_receiver) = watch::channel(AttachPhase::Ready);
        let (controls, mut control_events) = mpsc::channel::<StreamControlCommand>(8);
        let _control_task = Task(tokio::spawn(async move {
            while let Some(control) = control_events.recv().await {
                let _ = control.applied.send(());
            }
        }));
        let mut reader = Task(tokio::spawn(read_requests(
            state.clone(),
            server,
            replies,
            phase,
            controls,
        )));
        let mut requests = FrameWriter::new(client);
        requests
            .write(&ClientRequest::AttachInteractive {
                session: state.session_name.clone(),
                hello: Default::default(),
            })
            .await
            .unwrap();
        let initial_error = timeout(WAIT, async {
            loop {
                match events.recv().await {
                    Some(ServerEvent::ResourceObservationFailed { message }) => break message,
                    Some(_) => {}
                    None => panic!("connection closed before contention was reported"),
                }
            }
        })
        .await
        .expect("busy shared catalog must be reported without blocking attach");
        drop(lock);
        let mut subsequent_errors = Vec::new();
        // Reconciliation runs through the bounded I/O executor and can wait
        // behind another catalog operation; only attach itself has a short
        // deadline. The recovery must still arrive without another request.
        let snapshot_received = timeout(Duration::from_secs(60), async {
            loop {
                match events.recv().await {
                    Some(ServerEvent::ResourceSnapshot { .. }) => break,
                    Some(ServerEvent::ResourceObservationFailed { message }) => {
                        subsequent_errors.push(message);
                    }
                    Some(_) => {}
                    None => panic!("connection closed before resource snapshot"),
                }
            }
        })
        .await;
        if snapshot_received.is_err() {
            let direct_snapshot = crate::resources::snapshot(&state)
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:?}"));
            panic!("initial resource snapshot did not recover: initial={initial_error:?}, subsequent={subsequent_errors:?}, direct={direct_snapshot:?}");
        }
        drop(requests);
        reader.joined().await;
    }

    #[tokio::test]
    async fn progress_monitor_wait_starts_without_terminal_subscription() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sounds) = state_at(directory.path());
        let (client, server) = duplex(4096);
        let (replies, _reply_events) = DirectEventSender::channel(8);
        let (phase, _phase_receiver) = watch::channel(AttachPhase::Ready);
        let (controls, mut control_events) = mpsc::channel::<StreamControlCommand>(8);
        let mut reader = Task(tokio::spawn(read_requests(
            state, server, replies, phase, controls,
        )));
        let mut requests = FrameWriter::new(client);

        requests
            .write(&ClientRequest::WaitPaneProgressMonitor {
                request_id: 70,
                pane_id: ilium_core::NodeId(7),
                monitor_id: 9,
            })
            .await
            .unwrap();

        let control = timeout(WAIT, control_events.recv())
            .await
            .expect("progress monitor wait did not select a stream")
            .expect("progress monitor wait closed before selecting a stream");
        assert!(matches!(control.control, StreamControl::StreamNoTerminals));
        control
            .applied
            .send(())
            .expect("request reader stopped before stream selection applied");

        drop(requests);
        reader.joined().await;
    }

    #[tokio::test]
    async fn slow_repository_query_does_not_block_following_tree_mutation() {
        let directory = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .arg("init")
            .arg(directory.path())
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(directory.path())
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial"
            ])
            .status()
            .unwrap()
            .success());
        let (state, _sounds) = state_at(directory.path());
        let repository = ilium_git::discover(directory.path()).await.unwrap();
        let lock = state
            .workspace_repository_lock(&repository.common_dir)
            .await;
        let blocked_repository = lock.lock().await;
        let mut events = state.events.subscribe_owned();
        let (client, server) = duplex(16384);
        let (replies, mut reply_events) = DirectEventSender::channel(16);
        let (phase, _phase_receiver) = watch::channel(AttachPhase::Ready);
        let (controls, mut control_events) = mpsc::channel::<StreamControlCommand>(8);
        let mut control_task = Task(tokio::spawn(async move {
            while let Some(control) = control_events.recv().await {
                let _ = control.applied.send(());
            }
        }));
        let mut reader = Task(tokio::spawn(read_requests(
            state.clone(),
            server,
            replies,
            phase,
            controls,
        )));
        let mut requests = FrameWriter::new(client);
        requests
            .write(&ClientRequest::QueryRepoFacts {
                request_id: 71,
                project: ilium_core::ROOT_ID,
            })
            .await
            .unwrap();
        requests
            .write(&ClientRequest::NewGroup {
                parent_group: ilium_core::ROOT_ID,
                name: "responsive".into(),
            })
            .await
            .unwrap();
        let event = timeout(WAIT, events.recv())
            .await
            .expect("tree mutation stalled behind repository query")
            .unwrap();
        assert!(matches!(event, ServerEvent::TreeSnapshot(_)));
        let tree = state.tree.read().await;
        assert!(tree
            .all_ids()
            .any(|id| tree.get(id).is_some_and(|node| node.name == "responsive")));
        drop(tree);
        assert!(
            reply_events.try_recv().is_err(),
            "blocked query must not have completed"
        );
        drop(requests);
        reader.joined().await;
        control_task.joined().await;
        drop(blocked_repository);
    }

    async fn accept(state: &ServerState, message: &str, revision: u64) {
        let mut current = state.text_trigger_settings.write().await;
        current.settings = rules(message);
        current.revision = revision;
    }
    fn event(message: &str) -> ServerEvent {
        ServerEvent::TextTriggersChanged {
            settings: rules(message),
        }
    }
    async fn read<S: AsyncRead + Unpin>(stream: &mut S) -> ServerEvent {
        timeout(WAIT, ilium_ipc::read_frame(stream))
            .await
            .expect("frame timed out")
            .expect("frame decode failed")
    }

    #[tokio::test]
    async fn text_trigger_attach_and_live_broadcast_use_current_authority() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        accept(&state, "B", 2).await;
        let (server, mut client) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = tokio::sync::broadcast::channel(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (phase_tx, phase_rx) = watch::channel(AttachPhase::Replaying);
        direct_tx.send(event("A")).await.unwrap();
        broadcast_tx.send(event("A")).unwrap();
        let mut writer = Task(tokio::spawn(write_replies(
            server,
            broadcast_rx,
            direct_rx,
            phase_rx,
            mpsc::channel(1).1,
            Some(Arc::clone(&state)),
        )));
        assert_eq!(read(&mut client).await, event("B"));
        phase_tx.send_replace(AttachPhase::Ready);
        assert_eq!(read(&mut client).await, event("B"));
        drop(direct_tx);
        writer.joined().await;
    }

    #[tokio::test]
    async fn text_trigger_reader_exit_drain_cannot_restore_a_stale_payload() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        accept(&state, "B", 2).await;
        let (server, mut client) = duplex(4096);
        let (broadcast_tx, broadcast_rx) = tokio::sync::broadcast::channel(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (_phase_tx, phase_rx) = watch::channel(AttachPhase::Ready);
        direct_tx.send(event("A")).await.unwrap();
        broadcast_tx.send(event("A")).unwrap();
        drop(direct_tx);
        let mut writer = Task(tokio::spawn(write_replies(
            server,
            broadcast_rx,
            direct_rx,
            phase_rx,
            mpsc::channel(1).1,
            Some(Arc::clone(&state)),
        )));
        assert_eq!(read(&mut client).await, event("B"));
        assert_eq!(read(&mut client).await, event("B"));
        writer.joined().await;
    }

    #[tokio::test]
    async fn text_trigger_stalled_socket_releases_settings_and_orders_later_frames() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        accept(&state, "A", 1).await;
        let (server, mut client) = duplex(1);
        let writer_state = Arc::clone(&state);
        let mut writer = Task(tokio::spawn(async move {
            let mut framed = FrameWriter::new(server);
            let mut sequences = HashMap::new();
            write_server_event(
                &mut framed,
                event("stale"),
                &mut sequences,
                Some(&writer_state),
            )
            .await
            .unwrap();
            write_server_event(&mut framed, event("A"), &mut sequences, Some(&writer_state))
                .await
                .unwrap();
            assert!(sequences.is_empty());
        }));
        let mut prefix = [0_u8; 1];
        timeout(WAIT, client.read_exact(&mut prefix))
            .await
            .unwrap()
            .unwrap();
        let mut current = timeout(WAIT, state.text_trigger_settings.write())
            .await
            .expect("socket write retained the settings lock");
        current.settings = rules("B");
        current.revision = 2;
        drop(current);
        let mut reconstructed = (&prefix[..]).chain(&mut client);
        assert_eq!(read(&mut reconstructed).await, event("A"));
        assert_eq!(read(&mut reconstructed).await, event("B"));
        writer.joined().await;
    }

    #[tokio::test]
    async fn visible_preview_arrives_before_recovery_storage_is_available() {
        use crate::pane::{PaneResource, TerminalOrigin, TerminalPaneRuntime};
        use ilium_core::{PaneContentKind, ROOT_ID};

        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        let pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree.add_group(ROOT_ID, "fixture").unwrap();
            tree.add_pane(group, "terminal", PaneContentKind::Terminal)
                .unwrap()
        };
        let terminal = ilium_pty::PtySession::spawn(
            ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                .arg("-c")
                .arg("read gate; printf preview-ready; read hold"),
        )
        .unwrap();
        let mut output = terminal.subscribe_output_bytes();
        terminal
            .input_handle()
            .write(b"go\n")
            .unwrap()
            .wait()
            .await
            .unwrap();
        timeout(WAIT, async {
            loop {
                if output
                    .recv()
                    .await
                    .unwrap()
                    .bytes
                    .windows(b"preview-ready".len())
                    .any(|bytes| bytes == b"preview-ready")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        state.panes.write().await.insert(
            pane_id,
            PaneResource::Terminal(Box::new(TerminalPaneRuntime::new(
                terminal,
                TerminalOrigin::Command("fixture".into()),
                None,
                Duration::from_secs(1),
            ))),
        );
        let recovery = &state.execution.get().unwrap().visible_recovery;
        let limit = recovery.quota_group().snapshot().limits.worker_bytes;
        let pressure = recovery.reserve_storage(limit).await.unwrap();
        let (server, mut client) = duplex(1024 * 1024);
        let (control_tx, mut control_rx) = mpsc::channel(1);
        let (applied, _applied_rx) = oneshot::channel();
        let writer_state = Arc::clone(&state);
        let mut task = Task(tokio::spawn(async move {
            let mut writer = FrameWriter::new(server);
            let mut sequences = HashMap::new();
            let mut selection = TerminalStreamSelection::None;
            let mut pending = None;
            let mut open = true;
            apply_visible_pane_selection(
                &mut writer,
                &writer_state,
                &mut sequences,
                &mut selection,
                vec![pane_id],
                applied,
                &mut control_rx,
                &mut pending,
                &mut open,
            )
            .await
        }));
        assert!(matches!(
            read(&mut client).await,
            ServerEvent::NodeActivityChanged { .. }
        ));
        assert!(
            matches!(timeout(Duration::from_secs(1), read(&mut client)).await.expect("preview must not wait behind replay storage"), ServerEvent::ScreenPreview { pane_id: id, .. } if id == pane_id)
        );
        drop(pressure);
        assert!(task.joined().await);
        drop(control_tx);
        state.panes.write().await.clear();
    }

    #[tokio::test]
    async fn lag_recovery_drains_reply_holding_admission_storage() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        let execution = state.execution.get().unwrap();
        let quota = execution.client.quota_group().snapshot();
        let held = execution
            .client
            .try_reserve_storage(quota.limits.worker_bytes - quota.worker_bytes)
            .unwrap();
        let (direct_tx, mut direct_rx) =
            DirectEventSender::admitted_channel(1, execution.client.clone());
        direct_tx
            .send_with_storage(
                ServerEvent::Error {
                    message: "synthetic queued reply".into(),
                },
                Some(held),
            )
            .await
            .unwrap();
        let (server, mut client) = duplex(1024 * 1024);
        let mut writer = FrameWriter::new(server);
        let mut sequences = HashMap::new();
        assert!(timeout(
            WAIT,
            write_resynchronization(
                &mut writer,
                &state,
                &mut sequences,
                &TerminalStreamSelection::None,
                Some(&mut direct_rx),
            )
        )
        .await
        .expect("recovery must drain its own storage holder"));
        assert!(
            matches!(read(&mut client).await, ServerEvent::Error { message } if message == "synthetic queued reply")
        );
        assert!(execution.client.quota_group().snapshot().worker_bytes < quota.limits.worker_bytes);
    }

    #[tokio::test]
    async fn text_trigger_lag_repair_then_old_event_cannot_regress_settings() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        accept(&state, "B", 2).await;
        let (server, mut client) = duplex(64 * 1024);
        let mut writer = FrameWriter::new(server);
        let mut sequences = HashMap::new();
        let expected_count = handlers::resynchronization_events(&state, &sequences)
            .await
            .len();
        assert!(timeout(
            WAIT,
            write_resynchronization(
                &mut writer,
                &state,
                &mut sequences,
                &TerminalStreamSelection::None,
                None
            )
        )
        .await
        .unwrap());
        write_server_event(&mut writer, event("A"), &mut sequences, Some(&state))
            .await
            .unwrap();
        let mut saw_rules = false;
        for _ in 0..expected_count {
            let received = read(&mut client).await;
            assert!(!matches!(received, ServerEvent::InitialStateSyncComplete));
            saw_rules |= received == event("B");
        }
        assert!(saw_rules);
        assert_eq!(read(&mut client).await, event("B"));
    }

    #[tokio::test]
    async fn blocking_error_lag_repair_and_queued_old_event_use_current_authority() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _sound) = state_at(directory.path());
        state.record_blocking_error(None, "launch", "launch refused");
        let stale = ServerEvent::BlockingErrorsSnapshot {
            errors: state.blocking_errors_snapshot(),
        };
        state.clear_blocking_error(None, "launch");
        let (server, mut client) = duplex(64 * 1024);
        let mut writer = FrameWriter::new(server);
        let mut sequences = HashMap::new();
        let expected = handlers::resynchronization_events(&state, &sequences)
            .await
            .len();
        assert!(
            write_resynchronization(
                &mut writer,
                &state,
                &mut sequences,
                &TerminalStreamSelection::None,
                None
            )
            .await
        );
        write_server_event(&mut writer, stale, &mut sequences, Some(&state))
            .await
            .unwrap();
        let mut saw_empty_snapshot = false;
        for _ in 0..expected {
            if let ServerEvent::BlockingErrorsSnapshot { errors } = read(&mut client).await {
                assert!(errors.is_empty());
                saw_empty_snapshot = true;
            }
        }
        assert!(
            saw_empty_snapshot,
            "lag repair must replay the current empty error set"
        );
        assert!(
            matches!(read(&mut client).await, ServerEvent::BlockingErrorsSnapshot { errors } if errors.is_empty())
        );
    }

    #[tokio::test]
    async fn text_trigger_writer_refuses_snapshots_without_authority() {
        let mut writer = FrameWriter::new(tokio::io::sink());
        let mut sequences = HashMap::new();
        assert!(
            write_server_event(&mut writer, event("untrusted"), &mut sequences, None)
                .await
                .is_err()
        );
        assert!(sequences.is_empty());
    }
}

#[cfg(test)]
mod ordered_journal_connection_regressions {
    use super::*;
    use ilium_core::NodeId;
    use ilium_ipc::{read_frame, ServerEvent};
    use tokio::io::duplex;
    use tokio::time::{timeout, Duration};

    #[tokio::test]
    async fn ordered_journal_event_reaches_the_connection_writer() {
        let directory = tempfile::tempdir().expect("private directory");
        let (sound_requests, _sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "ordered-journal-writer".to_owned(),
            session_cwd: directory.path().to_path_buf(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("test.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: false,
        }));
        let execution = crate::execution::ServerExecution::start().expect("execution bank");
        assert!(state.events.initialize_journal(execution.quota_group()));
        let ordered_subscription = state
            .events
            .subscribe_ordered()
            .expect("connection joins initialized journal");

        let (server_stream, mut client_stream) = duplex(4096);
        let (_broadcast_tx, broadcast_rx) = tokio::sync::broadcast::channel::<Arc<ServerEvent>>(8);
        let (direct_tx, direct_rx) = DirectEventSender::channel(8);
        let (phase_tx, phase_rx) = watch::channel(AttachPhase::Ready);
        let (stream_control_tx, stream_control_rx) = mpsc::channel(1);
        let writer = tokio::spawn(write_replies_ordered(
            server_stream,
            broadcast_rx,
            ordered_subscription,
            direct_rx,
            phase_rx,
            stream_control_rx,
            Some(Arc::clone(&state)),
        ));

        let (applied_tx, applied_rx) = oneshot::channel();
        stream_control_tx
            .send(StreamControlCommand {
                control: StreamControl::StreamAllTerminals,
                applied: applied_tx,
            })
            .await
            .expect("writer remains open");
        timeout(Duration::from_secs(2), applied_rx)
            .await
            .expect("writer starts polling")
            .expect("writer acknowledges stream control");
        phase_tx.send_replace(AttachPhase::Ready);

        for revision in [42, 43] {
            let event = ServerEvent::NodeActivityChanged {
                node_id: NodeId(17),
                activity_revision: revision,
            };
            state
                .events
                .try_publish_ordered(event.clone(), 64)
                .expect("event is admitted into the ordered journal");
            let received = timeout(
                Duration::from_secs(2),
                read_frame::<ServerEvent, _>(&mut client_stream),
            )
            .await
            .expect("ordered event is delivered")
            .expect("event frame decodes");
            assert_eq!(received, event);
        }

        drop(direct_tx);
        writer.await.expect("writer task joins");
    }
}

#[cfg(test)]
mod text_trigger_ordering_regressions {
    use super::*;
    use ilium_ipc::{read_frame, TextTrigger, TextTriggerSettings};
    use tokio::io::duplex;
    use tokio::time::{timeout, Duration};

    async fn assert_newer_rules_survive_queued_old_event(lag: bool, drain: bool) {
        let directory = tempfile::tempdir().expect("private directory");
        let (sound_requests, sound_task) = crate::sounds::spawn(
            Arc::new(crate::NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "trigger-ordering".to_owned(),
            session_cwd: directory.path().to_path_buf(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("test.sock"),
            detection_config: crate::config::DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        initialize_fixture_execution(&state);
        let newer = TextTriggerSettings {
            triggers: vec![TextTrigger {
                id: "retained-newer-rule".to_owned(),
                regexp: "synthetic-ready".to_owned(),
                message: "synthetic-reply".to_owned(),
                ..TextTrigger::default()
            }],
        };
        {
            let mut accepted = state.text_trigger_settings.write().await;
            accepted.settings = newer.clone();
            accepted.revision = 2;
        }
        let (server_stream, mut client_stream) = duplex(16384);
        let (broadcast_tx, broadcast_rx) = tokio::sync::broadcast::channel(if lag { 2 } else { 8 });
        let (direct_tx, direct_rx) = DirectEventSender::channel(32);
        let (phase_tx, phase_rx) = watch::channel(AttachPhase::Ready);
        // Queue an older accepted broadcast before constructing the newer
        // authoritative attach snapshot. In the lag case force exactly one
        // dropped frame, retaining the older settings event after recovery.
        if lag {
            for _ in 0..2 {
                broadcast_tx
                    .send(ServerEvent::TreeSnapshot(ilium_core::Tree::new()))
                    .unwrap();
            }
        }
        broadcast_tx
            .send(ServerEvent::TextTriggersChanged {
                settings: TextTriggerSettings::default(),
            })
            .unwrap();
        if !lag {
            for event in handlers::initial_state_events(&state, true, false).await {
                direct_tx.send(event).await.unwrap();
            }
        }
        // Dropping the request side exercises the real final-broadcast drain;
        // keeping it open exercises the normal single-writer broadcast path.
        let keep_direct = if drain {
            drop(direct_tx);
            None
        } else {
            Some(direct_tx)
        };
        let writer = tokio::spawn(write_replies(
            server_stream,
            broadcast_rx,
            direct_rx,
            phase_rx,
            mpsc::channel(1).1,
            Some(Arc::clone(&state)),
        ));
        let mut delivered = Vec::new();
        timeout(Duration::from_secs(2), async {
            while delivered.len() < 2 {
                let event = read_frame::<ServerEvent, _>(&mut client_stream)
                    .await
                    .unwrap();
                if let ServerEvent::TextTriggersChanged { settings } = event {
                    delivered.push(settings);
                }
            }
        })
        .await
        .expect("two settings frames not delivered");
        drop(keep_direct);
        drop(phase_tx);
        drop(broadcast_tx);
        timeout(Duration::from_secs(2), writer)
            .await
            .expect("writer did not stop")
            .unwrap();
        sound_task.abort();
        let _ = sound_task.await;
        let authoritative = state.text_trigger_settings.read().await.settings.clone();
        println!(
            "{}",
            serde_json::json!({
                "type":"result", "lag":lag, "drain":drain,
                "delivered_rule_counts":delivered.iter().map(|settings| settings.triggers.len()).collect::<Vec<_>>(),
                "authoritative_rule_count":authoritative.triggers.len(),
            })
        );
        assert_eq!(
            delivered.first(),
            Some(&newer),
            "newer authority was not seeded first"
        );
        assert_eq!(
            delivered.last(),
            Some(&authoritative),
            "queued older TextTriggersChanged rolled the client list back after authoritative synchronization"
        );
    }

    #[tokio::test]
    async fn newer_attach_snapshot_survives_queued_old_trigger_broadcast() {
        assert_newer_rules_survive_queued_old_event(false, false).await;
    }
    #[tokio::test]
    async fn newer_attach_snapshot_survives_final_old_trigger_drain() {
        assert_newer_rules_survive_queued_old_event(false, true).await;
    }
    #[tokio::test]
    async fn newer_lag_snapshot_survives_retained_old_trigger_broadcast() {
        assert_newer_rules_survive_queued_old_event(true, false).await;
    }
}

#[cfg(test)]
#[path = "encoded_storage_tests.rs"]
mod encoded_storage_tests;

#[cfg(test)]
mod completed_request_storage_tests {
    use super::*;

    async fn decode_one(
        preparation: &crate::execution::ExecutionClient,
        connection_id: u64,
    ) -> ilium_execution::Retained<ClientRequest> {
        let (mut sender, receiver) = tokio::io::duplex(4096);
        ilium_ipc::write_frame(&mut sender, &ClientRequest::Detach)
            .await
            .unwrap();
        let mut reader = FrameReader::new(receiver);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            decode_client_request(&mut reader, preparation, connection_id),
        )
        .await
        .expect("a retained completed request must not consume the next decoder job")
        .unwrap()
    }

    #[tokio::test]
    async fn sixty_four_retained_completed_requests_do_not_exhaust_four_decoder_jobs() {
        let owner = crate::execution::ServerExecution::start().unwrap();
        let initial = owner.decoder.foundation.usage();
        let mut pending_handlers = Vec::new();
        for connection_id in 1..=64 {
            pending_handlers.push(decode_one(&owner.decoder, connection_id).await);
            let usage = owner.decoder.foundation.usage();
            assert_eq!(usage.jobs, initial.jobs);
            assert_eq!(usage.input_bytes, initial.input_bytes);
            assert!(
                usage.result_bytes > initial.result_bytes,
                "request backing remains charged throughout a pending handler"
            );
        }
        assert_eq!(pending_handlers.len(), 64);
        assert!(pending_handlers
            .iter()
            .all(|request| matches!(request.view(), ClientRequest::Detach)));
        drop(pending_handlers);
        assert_eq!(
            owner.decoder.foundation.usage().result_bytes,
            initial.result_bytes
        );
        owner.request_shutdown();
    }

    /// Catches a completed storage declaration whose owner metadata lies just
    /// above the original 192 MiB reservation, although bounded decode accepts
    /// the request at the unchanged 64 MiB allocation-policy ceiling.
    #[tokio::test]
    async fn allocation_ceiling_request_keeps_owner_metadata_without_refusing_conversion() {
        const MIB: usize = 1024 * 1024;
        let empty = ClientRequest::RenameNode {
            node_id: ilium_core::NodeId(2),
            title: String::new(),
            short_title: None,
            inferred_icon: None,
        };
        let empty_frame = ilium_ipc::encode_frame(&empty).unwrap();
        let (_, empty_bytes) =
            ilium_ipc::decode_bounded_frame_with_storage::<ClientRequest>(&empty_frame).unwrap();
        assert_eq!(empty_bytes % 3, 0);
        // The audited string visitor charges two bytes per string byte.
        // Fixed request/field handoffs are observed through the real decoder;
        // at most one allocation-policy byte remains below its literal limit.
        let title_len = (64 * MIB - empty_bytes / 3) / 2;
        let frame = ilium_ipc::encode_frame(&ClientRequest::RenameNode {
            node_id: ilium_core::NodeId(2),
            title: "x".repeat(title_len),
            short_title: None,
            inferred_icon: None,
        })
        .unwrap();
        let (preflight, declared_bytes) =
            ilium_ipc::decode_bounded_frame_with_storage::<ClientRequest>(&frame).unwrap();
        assert!(declared_bytes >= 192 * MIB - 3);
        assert!(declared_bytes <= 192 * MIB);
        drop(preflight);
        let covered =
            ilium_execution::retained_result_storage_bytes::<ClientRequest>(declared_bytes)
                .unwrap();
        assert!(
            covered > 192 * MIB,
            "the fixture must exercise the old metadata overflow"
        );

        let owner = crate::execution::ServerExecution::start().unwrap();
        let (sender, receiver) = tokio::io::duplex(4096);
        let mut writer = FrameWriter::new(sender);
        let mut reader = FrameReader::new(receiver);
        let (sent, decoded) = tokio::join!(
            writer.write_encoded(&frame),
            decode_client_request(&mut reader, &owner.decoder, 1),
        );
        sent.unwrap();
        let decoded =
            decoded.expect("a valid maximum-allocation request must keep its original capacity");
        match decoded.view() {
            ClientRequest::RenameNode { title, .. } => assert_eq!(title.len(), title_len),
            _ => panic!("decoded the wrong request"),
        }
        let usage = owner.decoder.foundation.usage();
        assert_eq!(usage.jobs, 0);
        assert_eq!(usage.input_bytes, 0);
        assert_eq!(usage.result_bytes, covered);
        drop(decoded);
        assert_eq!(owner.decoder.foundation.usage().result_bytes, 0);
        owner.request_shutdown();
    }

    #[tokio::test]
    async fn result_storage_conversion_refuses_shared_retention_and_growth_without_losing_charge() {
        let owner = crate::execution::ServerExecution::start().unwrap();
        let request = owner
            .decoder
            .run(
                ilium_execution::Lane::Cpu,
                ilium_execution::JobCost {
                    input_bytes: 4096,
                    result_bytes: 4096,
                },
                move |_| Ok::<_, std::io::Error>(ClientRequest::Detach),
            )
            .await
            .unwrap();
        let (request, retention) = request.into_parts();
        let other_owner = retention.clone();
        let mut request = retention.retain(request);
        let before = owner.decoder.foundation.usage();
        let minimum = ilium_execution::retained_result_storage_bytes::<ClientRequest>(0).unwrap();
        assert!(before.jobs > 0 && before.input_bytes > 0);
        assert_eq!(
            request.try_reduce_to_result_storage(minimum),
            Err(ilium_execution::RejectReason::Busy)
        );
        assert_eq!(
            owner.decoder.foundation.usage().input_bytes,
            before.input_bytes
        );
        assert_eq!(
            owner.decoder.foundation.usage().result_bytes,
            before.result_bytes
        );
        assert_eq!(owner.decoder.foundation.usage().jobs, before.jobs);
        drop(other_owner);
        assert_eq!(
            request.try_reduce_to_result_storage(before.result_bytes + 1),
            Err(ilium_execution::RejectReason::InvalidCost)
        );
        assert_eq!(
            owner.decoder.foundation.usage().result_bytes,
            before.result_bytes
        );
        assert_eq!(owner.decoder.foundation.usage().jobs, before.jobs);
        assert!(matches!(request.view(), ClientRequest::Detach));
        assert_eq!(
            request.try_reduce_to_result_storage(minimum - 1),
            Err(ilium_execution::RejectReason::InvalidCost)
        );
        assert_eq!(owner.decoder.foundation.usage().jobs, before.jobs);
        assert_eq!(
            owner.decoder.foundation.usage().input_bytes,
            before.input_bytes
        );
        assert_eq!(
            owner.decoder.foundation.usage().result_bytes,
            before.result_bytes
        );
        request.try_reduce_to_result_storage(minimum).unwrap();
        assert_eq!(owner.decoder.foundation.usage().jobs, 0);
        assert_eq!(owner.decoder.foundation.usage().input_bytes, 0);
        assert_eq!(owner.decoder.foundation.usage().result_bytes, minimum);
        assert!(matches!(
            ilium_execution::retained_result_storage_bytes::<ClientRequest>(usize::MAX),
            Err(ilium_execution::RejectReason::InvalidCost)
        ));
        drop(request);
        assert_eq!(owner.decoder.foundation.usage().result_bytes, 0);
        owner.request_shutdown();
    }
}
