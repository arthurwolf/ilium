//! `ilium-server`: owns all PTYs and the session tree for one session,
//! runs the adaptive agent-detection loop, and speaks the `ilium-ipc`
//! protocol over that session's Unix domain socket. See ARCHITECTURE.md
//! "Process architecture" and `CLAUDE.md`'s layering rules -- this crate
//! is the one place those pieces are wired together; each piece's actual logic
//! lives in its own module (or, for the tree/pty/detection primitives
//! themselves, in `ilium-core`/`ilium-pty`/`ilium-detect`).
//!
//! One process serves exactly one session (see `CLAUDE.md`: one UDS
//! socket per session, never multiplexed) -- there is no multi-session
//! registry here, unlike a hypothetical single "server for the whole
//! machine." [`ServerOptions`]/[`run`] take that session's resolved paths
//! directly rather than resolving them internally, so tests can point a
//! server at a tempdir without touching `~/.config`/`~/.local/share` (see
//! `crate::paths` for how `main` resolves the real paths).

mod agent_debug;
mod agent_delivery;
mod agent_identity_guard;
mod agent_prompt;
mod antigravity_statusline_delivery;
// Staged cache-wait observation and refresh (not yet wired into the server loop);
// remove this allowance when the detection loop calls it.
#[allow(dead_code)]
mod cache_refresh_request;
// Staged cache-wait observation and refresh (not yet wired into the server loop);
// remove this allowance when the detection loop calls it.
#[allow(dead_code)]
mod cache_refresh_transport;
// Staged cache-wait observation and refresh (not yet wired into the server loop);
// remove this allowance when the detection loop calls it.
#[allow(dead_code)]
mod cache_wait_evidence;
// Staged cache-wait observation and refresh (not yet wired into the server loop);
// remove this allowance when the detection loop calls it.
#[allow(dead_code)]
mod cache_wait_observation;
mod chatroom_router;
pub mod config;
mod config_refresh;
mod control_access;
pub mod custom_agent_config;
mod detection;
mod detection_effects;
pub mod error;
mod execution;
pub mod external_tasks;
mod foreground_observation;
mod git_status;
mod host_process_index;
mod http_api;
mod http_control;
mod initial_prompt;
mod ipc;
mod lifecycle_log;
mod monitoring_event_log;
mod monitoring_query;
mod monitoring_signals;
mod monitoring_transcript;
mod mouse;
mod native_terminal_spawn;
mod notifications;
mod pane;
pub mod paths;
mod persistence;
pub mod plugin_host;
pub mod polling_auth;
pub mod polling_checkpoint;
pub mod polling_config;
mod polling_detection;
mod polling_leader;
pub use polling_detection::PollingPaths;
pub mod polling_discovery;
pub mod polling_dispatch;
pub mod polling_evidence;
mod polling_feed;
mod polling_feed_transport;
mod polling_history;
pub mod polling_ledger;
mod polling_private_connection;
mod polling_projection;
pub mod polling_prompt;
mod polling_registry;
mod polling_subscription_reader;
#[cfg(all(test, target_os = "linux"))]
mod polling_test_support;
mod progress_monitor;
mod progress_watchdog;
mod prompt_queue;
mod ready_log;
mod recent_activity;
mod recovery;
mod repo_facts_cache;
pub mod resources;
mod scheduled_input;
mod session_backups;
mod session_id;
mod shell_title;
mod snapshot_io;
mod snapshot_state;
mod sound_settings_storage;
mod sounds;
mod startup_progress;
mod state;
mod status_screen_watch;
mod task_guard;
mod text_trigger_config;
mod text_triggers;
mod title_eligibility;
mod unrestored;
mod voice_relay;
mod workspace;
mod workspace_custody;
mod workspace_owner;
mod workspace_prune;
mod workspace_setup;
mod worktree_include;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ilium_detect::AgentSignature;
use ilium_transport::{Liveness, SessionEndpoint};

use crate::config::{DetectionConfig, HttpApiConfig, NotificationsConfig, SessionRecoveryConfig};
use crate::error::ServerError;
use crate::state::{ServerState, ServerStateOptions};
use crate::task_guard::AbortOnDropHandle;

pub use crate::execution::ServerResources;

pub use crate::sounds::{NoopSoundPlayer, SoundPlayer, SystemSoundPlayer};

/// Server-owned publication target for the log file chosen by the launcher.
/// The detached child writes this only after its Unix socket is bound, so an
/// unsuccessful daemon launch can never replace metadata for a still-live
/// previous server.
#[derive(Debug, Clone)]
pub struct ReadyLogMetadata {
    pub active_log_path_file: PathBuf,
    pub log_path: PathBuf,
}

/// Everything [`run`] needs to serve one session. Constructed by `main`
/// from CLI-resolved project paths, or directly
/// by tests with tempdir paths -- either way `run` itself never touches
/// `directories::ProjectDirs`.
pub struct ServerOptions {
    /// None keeps embedded and isolated consumers away from user polling data.
    pub polling_paths: Option<PollingPaths>,
    /// Shared durable resource catalog, resolved by the composition root.
    /// None disables resource coordination for explicitly isolated consumers.
    pub resource_catalog_path: Option<PathBuf>,
    pub session_name: String,
    pub socket_path: PathBuf,
    pub snapshot_path: PathBuf,
    /// Optional ready handshake used by the real CLI. Unit/integration tests
    /// may omit it when they do not exercise the launcher lifecycle.
    pub ready_log_metadata: Option<ReadyLogMetadata>,
    /// Project directory the CLI used to create this session. It is needed
    /// as the hard boundary for pane cwd and agent transcript ownership.
    pub session_cwd: PathBuf,
    /// User home containing the local built-in provider transcript stores.
    pub home_dir: PathBuf,
    pub detection_config: DetectionConfig,
    pub notifications_config: NotificationsConfig,
    pub sound_settings: ilium_sound::SoundSettings,
    /// Path watched by detached servers so changes made from a different
    /// project session also apply. Tests pass `None` to stay hermetic.
    pub sound_config_path: Option<PathBuf>,
    pub sound_player: Arc<dyn SoundPlayer>,
    /// User-configured agent signatures (`config::ServerConfig::custom_signatures`)
    /// to check alongside `ilium-detect`'s built-in registry -- threaded
    /// straight through to `ServerState` and from there into every
    /// detection-loop tick's `identify_agent_with_extra` call.
    pub custom_signatures: Vec<AgentSignature>,
    pub session_recovery: SessionRecoveryConfig,
    /// Initial automatic session-backup setting from the shared config file.
    pub session_backups_enabled: bool,
    /// Initial recorder policy loaded from `[ui]`. Live clients can update it
    /// without restarting the detached server.
    pub agent_debug_menu_enabled: bool,
    /// Loopback HTTP API listener configuration loaded from `[api]`.
    pub http_api: HttpApiConfig,
    /// Initial policy loaded from `[ui]`, for whether the server accepts
    /// `SetPaneProgressMonitor` at all. Live clients can update it without
    /// restarting the detached server -- see
    /// `ClientRequest::UpdateProgressMonitorEnabled`.
    pub progress_monitor_enabled: bool,
}

/// How long `run` waits after a `KillSession` shutdown signal before
/// aborting still-open connection tasks and returning. Long enough for
/// each attached connection's writer loop to wake on the just-broadcast
/// final `TreeSnapshot` and flush it (a single `write_frame` call over a
/// local UDS), short enough that a deliberate shutdown still completes
/// promptly.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(200);

/// Runs the server until a `KillSession` request is handled or the UDS
/// listener itself fails unrecoverably. It removes only a stale socket file;
/// a socket that accepts a connection belongs to a live server and is never
/// displaced.
pub async fn run(options: ServerOptions) -> Result<(), ServerError> {
    // Embedders and independent fixtures retain their own quota identity;
    // only the binary's explicit bootstrap designates a permanent process root.
    run_with_resources(options, ServerResources::new()).await
}

/// Runs with the exact root and admission wake created before startup logging.
/// Consuming the resource value prevents an accidental second bank from using
/// the same bootstrap value; clones held by logger/storage retain the ledger.
pub async fn run_with_resources(
    mut options: ServerOptions,
    resources: ServerResources,
) -> Result<(), ServerError> {
    let endpoint = SessionEndpoint::from_path(&options.socket_path);
    // A live session must never be displaced; only a crashed predecessor's
    // debris may be cleared, which `bind` does for itself.
    if endpoint.probe_liveness() == Liveness::Live {
        return Err(ServerError::SessionAlreadyRunning(
            options.socket_path.clone(),
        ));
    }
    let listener = endpoint
        .bind()
        .await
        .map_err(|source| ServerError::SocketBind {
            path: options.socket_path.clone(),
            source: std::io::Error::other(source),
        })?;
    let execution = execution::ServerExecution::start_with_resources(resources)?;
    if let Some(ready_log_metadata) = options.ready_log_metadata.take() {
        ready_log::publish(&execution.client, ready_log_metadata).await?;
    }
    tracing::info!(
        session_name = %options.session_name,
        session_cwd = %options.session_cwd.display(),
        socket_path = %options.socket_path.display(),
        snapshot_path = %options.snapshot_path.display(),
        "detached session server listening"
    );

    // Admit the original startup allocation before publishing State or readers.
    let admitted_sound_settings =
        sounds::SharedSoundSettings::try_new(&execution.client, options.sound_settings).map_err(
            |(reason, _original)| {
                std::io::Error::other(format!(
                    "initial sound settings admission refused: {reason:?}"
                ))
            },
        )?;
    let (sound_requests, sound_playback_task) =
        sounds::spawn(Arc::clone(&options.sound_player), execution.client.clone());
    // See `task_guard`'s module doc: wrapping every long-lived child task's
    // handle here, immediately at the spawn site, ties each task's lifetime
    // to this `run` future's own stack frame -- so cancelling `run`'s task
    // from the outside (rather than only this function's own post-`select!`
    // cleanup below) is now guaranteed to stop all of them too.
    let sound_playback_task = AbortOnDropHandle::new(sound_playback_task);
    let state = Arc::new(ServerState::new(ServerStateOptions {
        session_name: options.session_name,
        session_cwd: options.session_cwd,
        home_dir: options.home_dir,
        snapshot_path: options.snapshot_path,
        socket_path: options.socket_path.clone(),
        detection_config: options.detection_config,
        notifications_config: options.notifications_config,
        sound_settings: admitted_sound_settings,
        sound_requests,
        custom_signatures: options.custom_signatures,
        agent_debug_menu_enabled: options.agent_debug_menu_enabled,
        progress_monitor_enabled: options.progress_monitor_enabled,
    }));
    // This fresh State has not been published; a duplicate bootstrap would
    // indicate a composition-root bug, rather than silently multiplying pools.
    if state.execution.set(execution).is_err() {
        return Err(std::io::Error::other("server execution was already started").into());
    }
    let polling_paths = options.polling_paths.take();
    if let Some(paths) = polling_paths.as_ref() {
        if let Some(execution) = state.execution.get() {
            if let Err(error) = state
                .polling
                .initialize(paths.clone(), &execution.client)
                .await
            {
                state.record_blocking_error(None, "polling_initialize", &error);
            }
        }
    }
    // Every configured server publishes independently of optional resources or
    // leadership. This is only a discovery hint; private feeds authenticate peers.
    let polling_publication =
        if let (Some(paths), Some(execution)) = (polling_paths.as_ref(), state.execution.get()) {
            match polling_registry::publish(
                &execution.client,
                paths.registry_directory.clone(),
                state.polling.incarnation(),
                options.socket_path.clone(),
            )
            .await
            {
                Ok(publication) => Some(publication),
                Err(error) => {
                    state.record_blocking_error(None, "polling_registry_publish", &error);
                    None
                }
            }
        } else {
            None
        };
    if let Err(error) = control_access::initialize(&state).await {
        // Credential admission is optional for the ordinary server, but never
        // optional for automation writes: authentication remains unavailable.
        tracing::warn!(operation = "control_initialize", %error, "automation access unavailable; continuing ordinary server startup");
    }
    // Reconcile the durable task ledger before exposing its API. A damaged ledger
    // stays intact and its API fails closed; ordinary terminal service can continue.
    let external_task_path = state.snapshot_path.with_extension("external-tasks.json");
    if let Some(execution) = state.execution.get() {
        let recovered = execution
            .client
            .run(
                ilium_execution::Lane::Io,
                ilium_execution::JobCost {
                    input_bytes: 32 * 1024 * 1024,
                    result_bytes: 4096,
                },
                move |_| {
                    let store = external_tasks::ExternalTaskStore::new(external_task_path)
                        .map_err(|error| error.to_string())?;
                    store
                        .snapshot()
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                },
            )
            .await;
        if let Err(error) = recovered {
            state.record_blocking_error(None, "external_tasks", &error.to_string());
        }
    }
    if let Some(path) = options.resource_catalog_path {
        let _ = state.resources.set(resources::ResourceService::new(path));
    }
    let execution = state
        .execution
        .get()
        .expect("the execution owner was set above");
    if !state.events.initialize_journal(execution.quota_group()) {
        return Err(std::io::Error::other("server event journal was already initialized").into());
    }
    let lifecycle_path =
        lifecycle_log::path_for_snapshot(&state.snapshot_path, &state.session_name);
    if state
        .lifecycle_log
        .set(lifecycle_log::LifecycleLog::start(
            execution.client.clone(),
            lifecycle_path,
        ))
        .is_err()
    {
        return Err(std::io::Error::other("server lifecycle log was already started").into());
    }
    let (executable, build) = read_build_identity(&execution.client).await;
    lifecycle_log::record(
        &state,
        lifecycle_log::LifecycleEvent::ServerStarted {
            executable,
            build,
            session: state.session_name.clone(),
            snapshot_path: state.snapshot_path.display().to_string(),
        },
    );
    let startup = startup_progress::Publisher::bind(&state, &options.socket_path).await;
    if let Some(phase) = &startup {
        phase
            .publish("Starting the session server", "Preparing workers", 0, 0)
            .await;
    }
    if let Some(path) = &options.sound_config_path {
        // Invariant: this fresh ServerState has not been shared with consumers.
        state
            .text_trigger_config_path
            .set(path.clone())
            .expect("a fresh server has no Text Trigger source");
        if let Err(error) = text_trigger_config::refresh(&state).await {
            tracing::warn!(%error, "Text Triggers startup load failed; retaining accepted rules");
        }
    }
    state.set_session_backups_enabled(options.session_backups_enabled);

    // Capture before loading can normalize an older snapshot in place, and
    // before StartFresh's first write can replace the existing session.
    let initial_backup_bucket = session_backups::capture_on_start(&state).await;
    // The rolling backups above are bucketed per half hour, so two starts in
    // one bucket share one copy. Keep the exact file each of the last two
    // starts loaded as well, independent of the backup setting.
    preserve_pre_restore_copy(&state).await;

    if !matches!(options.session_recovery, SessionRecoveryConfig::StartFresh) {
        if let Some(phase) = &startup {
            phase
                .publish(
                    "Loading the saved session",
                    "Reading the session snapshot",
                    0,
                    0,
                )
                .await;
        }
        match persistence::load_snapshot_for_state(&state).await {
            Ok(Some(snapshot))
                if matches!(
                    options.session_recovery,
                    SessionRecoveryConfig::AskBeforeRestore
                ) =>
            {
                if state.recovery.install_initial(snapshot).await.is_err() {
                    return Err(snapshot_io::admission_error(
                        &state.snapshot_path,
                        "recovery owner admission",
                        "initial recovery slot was already occupied",
                    ));
                }
            }
            Ok(Some(snapshot)) => {
                if restore_snapshot(&state, snapshot).await.is_break() {
                    return Err(snapshot_io::admission_error(
                        &state.snapshot_path,
                        "restore frame admission",
                        "snapshot restoration has no admitted CPU destruction owner",
                    ));
                }
            }
            Ok(None) => {}
            // An admission failure is not an empty session. Starting the
            // fresh writer here could overwrite the intact recovery source.
            Err(
                error @ ServerError::Snapshot {
                    source: crate::error::SnapshotError::ResourceAdmission(_),
                    ..
                },
            ) => return Err(error),
            Err(error) => tracing::warn!("failed to load crash-recovery snapshot: {error}"),
        }
    }

    if let Some(phase) = &startup {
        phase.finish().await;
    }
    let _resource_task = AbortOnDropHandle::new(resources::spawn(Arc::clone(&state)));
    let detection_task = AbortOnDropHandle::new(detection::spawn(Arc::clone(&state)));
    let workspace_git_requests = state.take_workspace_git_full_receiver().await;
    let git_status_task = AbortOnDropHandle::new(git_status::spawn(
        Arc::clone(&state),
        workspace_git_requests,
    ));
    let http_api_task =
        AbortOnDropHandle::new(http_api::spawn(Arc::clone(&state), options.http_api));
    let scheduled_input_task = AbortOnDropHandle::new(scheduled_input::spawn(Arc::clone(&state)));
    let progress_watchdog_task =
        AbortOnDropHandle::new(progress_watchdog::spawn(Arc::clone(&state)));
    let chatroom_router_task = AbortOnDropHandle::new(chatroom_router::spawn(Arc::clone(&state)));
    let mut snapshot_writer_task =
        AbortOnDropHandle::new(persistence::spawn_snapshot_writer(Arc::clone(&state)));
    let session_backup_task = AbortOnDropHandle::new(session_backups::spawn(
        Arc::clone(&state),
        initial_backup_bucket,
    ));
    let polling_leader_task = polling_paths
        .clone()
        .map(|paths| AbortOnDropHandle::new(polling_leader::spawn(Arc::clone(&state), paths)));
    let polling_config_watcher_task = polling_paths.map(|paths| {
        AbortOnDropHandle::new(polling_detection::spawn_config_watcher(
            Arc::clone(&state),
            paths,
        ))
    });
    let sound_config_watcher_task = options
        .sound_config_path
        .clone()
        .map(|path| AbortOnDropHandle::new(sounds::spawn_config_watcher(Arc::clone(&state), path)));

    tokio::select! {
        () = ipc::accept_loop(Arc::clone(&state), listener) => {}
        () = state.shutdown.notified() => {
            tracing::info!("session {:?} received a shutdown signal", state.session_name);
        }
    }

    detection_task.abort();
    git_status_task.abort();
    http_api_task.abort();
    scheduled_input_task.abort();
    progress_watchdog_task.abort();
    chatroom_router_task.abort();
    if let Some(task) = sound_config_watcher_task {
        task.abort();
    }
    if let Some(task) = polling_leader_task {
        task.abort();
    }
    if let Some(task) = polling_config_watcher_task {
        task.abort();
    }
    session_backup_task.abort();
    // Gives already-broadcast events (notably `KillSession`'s final
    // `TreeSnapshot`) a chance to actually reach attached clients before
    // their connection tasks are cancelled -- see this constant's doc
    // comment.
    tokio::time::sleep(SHUTDOWN_GRACE_PERIOD).await;
    state.abort_all_connection_tasks();
    // The semantic drain closes recovery admission, joins its accepted task,
    // and retires any unchosen original before final snapshot I/O and bank stop.
    // Remove the owned hint before the execution bank stops. Never remove a
    // record whose inode has been replaced by another publisher.
    if let (Some(publication), Some(execution)) = (polling_publication, state.execution.get()) {
        if let Err(error) = polling_registry::remove(&execution.client, publication).await {
            state.record_blocking_error(None, "polling_registry_remove", &error);
        }
    }
    let drain_result = drain_session_work(&state, &mut snapshot_writer_task).await;
    sound_playback_task.abort();

    // Best-effort: a clean `KillSession` shutdown has usually already
    // removed this file itself, so `NotFound` is the common, silent case --
    // but any other failure (e.g. a permissions problem) is worth a warning
    // rather than being discarded, matching `ipc::handlers::handle_kill_session`'s
    // identical cleanup.
    // A no-op where endpoints have no filesystem presence.
    if let Err(error) = endpoint.remove_stale() {
        tracing::warn!(
            "failed to remove session endpoint {:?} on shutdown: {error}",
            options.socket_path
        );
    }
    tracing::info!(session_name = %state.session_name, "detached session server stopped");
    drain_result
}

/// Drain accepted semantic work and ordered persistence before stopping their bank.
/// Call after connection cancellation so new client work cannot enter the drain.
pub(crate) async fn drain_session_work(
    state: &Arc<ServerState>,
    snapshot_writer_task: &mut AbortOnDropHandle<()>,
) -> Result<(), ServerError> {
    // Worktree requests are server-owned after dispatch. Joining here keeps
    // an in-flight Git add or its exact rollback from being cut off by
    // session shutdown, even if the requesting socket already disappeared.
    let recovery_result = state
        .recovery
        .close_and_drain()
        .await
        .map_err(|message| snapshot_io::error(&state.snapshot_path, "recovery drain", message));
    if let Err(error) = &recovery_result {
        tracing::error!(%error, "session recovery did not settle successfully");
    }
    state.stop_unrestored_retry_task();
    state.finish_workspace_creation_tasks().await;
    if let Some(log) = state.lifecycle_log.get() {
        log.shutdown().await;
    }

    // No coordinator may retain a dirty claim when final persistence starts.
    // Finish its original in-flight ACK/failure bookkeeping before inspecting
    // dirty state; a clean discard remains clean rather than forcing a save.
    state.stop_snapshot_writer();
    let writer_result = snapshot_writer_task.settle().await.map_err(|error| {
        snapshot_io::error(
            &state.snapshot_path,
            "snapshot coordinator join",
            error.to_string(),
        )
    });
    if let Err(error) = &writer_result {
        state.record_snapshot_writer_failure();
        tracing::error!(%error, "snapshot coordinator did not finish successfully");
    }
    // A cancelled outer drain may retry after the original handle was reaped.
    // Never turn its earlier join failure into a later successful shutdown.
    let writer_result = writer_result.and_then(|()| {
        if state.snapshot_writer_failed() {
            Err(snapshot_io::error(
                &state.snapshot_path,
                "snapshot coordinator join",
                "the original snapshot coordinator failed",
            ))
        } else {
            Ok(())
        }
    });
    // An unchosen original is intentionally retained on normal shutdown.
    // A failed accepted resolution is reported by recovery_result above.
    let flush_result = if state.recovery.preserves_original() {
        Ok(())
    } else {
        persistence::try_flush_pending_snapshot(state).await
    };
    if let Err(error) = &flush_result {
        tracing::error!(%error, "final snapshot write did not complete successfully");
    }
    {
        let _write_guard = state.snapshot_write_lock.lock().await;
    }
    let io_result = persistence::shutdown_snapshot_service(state).await;
    if let Err(error) = &io_result {
        tracing::error!(%error, "snapshot I/O shutdown did not complete successfully");
    }
    // Accepted recovery, workspace mutations and final persistence can still
    // require this bank. Stop it only after those owners drain;
    // final codec events were already flushed during the grace period above.
    if let Some(publisher) = state.startup_progress.get() {
        if let Some(phase) = publisher.begin() {
            phase.finish().await;
        }
    }
    if let Some(execution) = state.execution.get() {
        execution.request_shutdown();
    }
    // Cleanup is complete even when one of the earlier stages failed. Report
    // the first failure; the independent stage errors were all logged above.
    recovery_result
        .and(writer_result)
        .and(flush_result)
        .and(io_result)
}

/// Owned restoration frame: poll on the coordination runtime, retire on CPU.
pub(crate) type SnapshotRestoreFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;

async fn snapshot_restore_frame(state: Arc<ServerState>, snapshot: persistence::SessionSnapshot) {
    restore_snapshot_data(&state, snapshot).await;
}

pub(crate) fn snapshot_restore_frame_bytes() -> usize {
    fn frame_size<F>(_: fn(Arc<ServerState>, persistence::SessionSnapshot) -> F) -> usize {
        std::mem::size_of::<F>()
    }
    frame_size(snapshot_restore_frame)
}

pub(crate) fn boxed_snapshot_restore_future(
    state: Arc<ServerState>,
    snapshot: persistence::SessionSnapshot,
) -> SnapshotRestoreFuture {
    Box::pin(snapshot_restore_frame(state, snapshot))
}

/// Applies a crash-recovery snapshot: replaces `state.tree` wholesale (the
/// snapshot already *is* the tree -- no need to rebuild it node-by-node) and
/// respawns/registers every snapshotted pane's resource via
/// `ipc::handlers::spawn_and_register_pane`, the same function a live
/// client's `NewPane` request uses.
///
/// This function has two callers: `run`'s own boot sequence (when
/// `SessionRecoveryConfig` is not `AskBeforeRestore`, the tree is still
/// empty at this point so there is nothing to orphan) and the server-owned
/// `recovery::resolve` task (when it *is* `AskBeforeRestore`, the server
/// serves requests -- including `NewPane` --
/// against an empty tree for as long as the restore decision is pending,
/// so by the time this runs `state.tree`/`state.panes` may already hold
/// live panes the snapshot knows nothing about). Because `state.tree` is
/// about to be replaced wholesale by `snapshot.tree` -- a tree built by an
/// unrelated `Tree::new()` node-id counter in a previous process, so its
/// ids collide with the live tree's ids by coincidence, not by identity --
/// every `PaneResource` already registered in `state.panes` at this instant
/// is stale regardless of whether its node id happens to also appear in
/// `snapshot.tree`. All of them are torn down here before the tree is
/// overwritten, exactly like the unconditional `panes.drain()` in
/// `ipc::handlers::handle_kill_session` -- otherwise a `PaneResource` (PTY
/// child process, reader thread, output journal, forwarder task) could stay
/// registered in `state.panes` forever, keyed by a node id that either no
/// longer resolves to a pane in the new tree or, worse, now resolves to an
/// unrelated node the snapshot introduced.
///
/// A pane that fails to respawn remains in the tree as an unrestored
/// placeholder, retaining its command for a later retry. One failed pane
/// never aborts restoration of the others.
pub(crate) async fn restore_snapshot(
    state: &Arc<ServerState>,
    snapshot: crate::snapshot_io::LoadedSnapshot,
) -> std::ops::ControlFlow<crate::snapshot_io::LoadedSnapshot, ()> {
    match snapshot.into_restore_future(Arc::clone(state)) {
        std::ops::ControlFlow::Continue(mut frame) => {
            // Poll on the original coordination runtime. Cancellation drops
            // only this retiring handle; the actual future, pending iterators,
            // originals and held locks are destroyed by the existing CPU bank.
            frame.as_mut().await;
            std::ops::ControlFlow::Continue(())
        }
        std::ops::ControlFlow::Break(snapshot) => {
            #[cfg(test)]
            {
                // Independent no-bank fixtures qualify restore semantics only.
                let (snapshot, storage) = snapshot.into_parts();
                state.retain_snapshot_read_storage(storage);
                restore_snapshot_data(state, snapshot).await;
                std::ops::ControlFlow::Continue(())
            }
            #[cfg(not(test))]
            {
                // Preserve the exact original for the semantic owner to retry.
                std::ops::ControlFlow::Break(snapshot)
            }
        }
    }
}

/// The running executable and the install record written beside it by
/// `tools/install-from-receipt.py` (`<executable>.build.json`).
async fn read_build_identity(
    client: &execution::ExecutionClient,
) -> (Option<String>, Option<serde_json::Value>) {
    let Ok(executable) = std::env::current_exe() else {
        return (None, None);
    };
    let executable_text = executable.display().to_string();
    let mut record_path = executable.into_os_string();
    record_path.push(".build.json");
    let record_path = std::path::PathBuf::from(record_path);
    let cost = ilium_execution::JobCost {
        input_bytes: 256 * 1024,
        result_bytes: 256 * 1024,
    };
    let result = client
        .run(ilium_execution::Lane::Io, cost, move |_context| {
            let metadata = std::fs::metadata(&record_path)?;
            if metadata.len() > 64 * 1024 {
                return Err(std::io::Error::other("install record is too large"));
            }
            std::fs::read(&record_path)
        })
        .await;
    let build = match result {
        Ok(bytes) => serde_json::from_slice(&bytes.into_parts().0).ok(),
        Err(_) => None,
    };
    (Some(executable_text), build)
}

/// Copies the snapshot about to be loaded to `<name>.pre-restore.json`,
/// keeping the previous start's copy as `<name>.pre-restore.1.json`.
async fn preserve_pre_restore_copy(state: &Arc<ServerState>) {
    let Some(execution) = state.execution.get() else {
        return;
    };
    let source = state.snapshot_path.clone();
    let Some(stem) = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
    else {
        return;
    };
    let current = source.with_file_name(format!("{stem}.pre-restore.json"));
    let previous = source.with_file_name(format!("{stem}.pre-restore.1.json"));
    let cost = ilium_execution::JobCost {
        input_bytes: 64 * 1024,
        result_bytes: 4096,
    };
    let result = execution
        .client
        .run(ilium_execution::Lane::Io, cost, move |_context| {
            if !source.is_file() {
                return Ok(());
            }
            if current.is_file() {
                std::fs::rename(&current, &previous)?;
            }
            let temporary = current.with_extension("json.partial");
            std::fs::copy(&source, &temporary)?;
            ilium_platform::secure_fs::restrict_file_to_owner(&temporary)?;
            std::fs::rename(&temporary, &current)
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(?error, "pre-restore snapshot copy failed");
    }
}

async fn restore_snapshot_data(
    state: &Arc<ServerState>,
    mut snapshot: persistence::SessionSnapshot,
) {
    let startup = state
        .startup_progress
        .get()
        .and_then(startup_progress::Publisher::begin);
    let pane_count = snapshot.panes.len();
    let persisted_progress_monitors = std::mem::take(&mut snapshot.progress_monitors);
    let persisted_close_preferences = std::mem::take(&mut snapshot.workspace_close_preferences);
    let persisted_recaps = std::mem::take(&mut snapshot.recaps);
    state.agent_debug.restore(snapshot.agent_debug_logs).await;
    #[cfg(test)]
    state.recovery.notify_restore_prepublication();
    // Prune checks the entire tree under this fence. Publish a restored tree
    // under the same fence so a new worktree user cannot appear after that
    // check and before Git removal. Respawn takes the fence again later.
    let publish_guard = state.workspace_spawn_lock.lock().await;
    {
        let mut tree = state.tree.write().await;
        *tree = snapshot.tree;
        state.events.sync_monitoring_tree(&tree);
        let mut preferences = state.workspace_close_preferences.write().await;
        preferences.clear();
        for preference in persisted_close_preferences {
            if tree
                .pane_workspace(preference.pane_id)
                .is_some_and(|workspace| {
                    workspace.workspace_id == preference.workspace_id
                        && workspace.worktree_root == preference.worktree_root
                })
            {
                preferences.insert(
                    preference.pane_id,
                    crate::state::WorkspaceClosePreference {
                        pane_id: preference.pane_id,
                        workspace_id: preference.workspace_id,
                        worktree_root: preference.worktree_root,
                        policy: preference.policy,
                    },
                );
            }
        }
        drop(preferences);
        {
            let mut recaps = state.recaps.write().await;
            recaps.clear();
            for recap in persisted_recaps {
                if tree.get(recap.pane_id).is_some() {
                    recaps.insert(recap.pane_id, recap);
                }
            }
        }
        // Presentation state contains the previous process's monitor IDs.
        // Clear it before respawning panes; each valid persisted registration
        // below receives a fresh process-local generation and republishes its
        // latest state. A missing, invalid, orphaned, or disabled monitor can
        // therefore never leave an unfenced stale percentage on screen.
        let pane_ids: Vec<ilium_core::NodeId> = tree.all_ids().collect();
        for pane_id in pane_ids {
            let _ = tree.replace_pane_progress(pane_id, Vec::new());
        }
        // Keep the write guard held across the unconditional pane-registry
        // drain below -- see `ipc::handlers::spawn_and_register_pane_in_directory`'s
        // doc comment for why this tree-overwrite-then-sweep pair must stay
        // atomic with respect to that function's own tree-check-then-
        // panes-insert pair, under the "tree before panes" ordering
        // `state.rs` documents. Only dropped once this whole block ends,
        // which is also before the per-pane respawn loop below takes its
        // own `tree` lock per iteration.
        //
        // Every entry in `state.panes` at this point predates the snapshot
        // (see this function's doc comment for why matching node ids across
        // the two trees would be coincidental, not meaningful), so this
        // drains the whole registry rather than filtering it -- mirroring
        // `ipc::handlers::handle_kill_session`.
        let mut panes = state.panes.write().await;
        for (pane_id, resource) in panes.drain() {
            ipc::handlers::teardown_pane_resource(pane_id, resource);
        }
        // Every saved pane is registered as unrestored before any process
        // starts. A snapshot written mid-restore, or after a failed start,
        // therefore still contains every saved pane exactly as loaded.
        for pane_snapshot in &snapshot.panes {
            if tree.get(pane_snapshot.node_id).is_some() {
                panes.insert(
                    pane_snapshot.node_id,
                    pane::PaneResource::Unrestored(Box::new(pane::UnrestoredPane::queued(
                        pane_snapshot.kind.clone(),
                    ))),
                );
            }
        }
        drop(panes);
    }
    drop(publish_guard);
    #[cfg(test)]
    state.recovery.after_restore_publication.notify_waiters();
    state.workspace_git_status_cache.write().await.clear();

    // A malformed snapshot may repeat a pane ID. Preserve the old serial
    // handling in that case instead of launching the same pane concurrently.
    let duplicate_pane_id = snapshot.panes.iter().enumerate().any(|(index, pane)| {
        snapshot.panes[..index]
            .iter()
            .any(|earlier| earlier.node_id == pane.node_id)
    });
    let mut panes = snapshot.panes;
    if !duplicate_pane_id {
        // Interleave launch directories before assigning lanes. A backlog in
        // one directory should not consume every lane ahead of an unrelated
        // directory; within each directory the saved order is retained.
        let tree = state.tree.read().await;
        let estimate = panes.iter().try_fold(0_usize, |total, pane| {
            let directory = tree
                .pane_cwd(pane.node_id)
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(&state.session_cwd);
            total
                .checked_add(512)?
                .checked_add(directory.as_os_str().len())
        });
        let storage = estimate.and_then(|bytes| {
            state
                .execution
                .get()?
                .client
                .try_reserve_storage(bytes)
                .ok()
        });
        if let Some(_storage) = storage {
            let mut directory_counts = std::collections::HashMap::new();
            let mut ranked = Vec::with_capacity(panes.len());
            for pane in panes {
                let directory = tree
                    .pane_cwd(pane.node_id)
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or(&state.session_cwd)
                    .to_path_buf();
                let count = directory_counts.entry(directory).or_insert(0_usize);
                ranked.push((*count, pane));
                *count += 1;
            }
            ranked.sort_by_key(|(rank, _)| *rank);
            panes = ranked.into_iter().map(|(_, pane)| pane).collect();
        }
        drop(tree);
    }
    let work = tokio::sync::Mutex::new(RestorePaneWork {
        pending: panes.into_iter(),
        completed: 0,
        failed: Vec::new(),
        missing_workspace: Vec::new(),
    });
    // These lanes are part of the pre-admitted restore future, not detached
    // tasks: cancellation and destruction retain the existing CPU owner.
    // Repository custody still serializes launches that share a repository.
    if duplicate_pane_id {
        restore_pane_lane(state, &work, startup.as_ref(), pane_count).await;
    } else {
        tokio::join!(
            restore_pane_lane(state, &work, startup.as_ref(), pane_count),
            restore_pane_lane(state, &work, startup.as_ref(), pane_count),
            restore_pane_lane(state, &work, startup.as_ref(), pane_count),
            restore_pane_lane(state, &work, startup.as_ref(), pane_count),
        );
    }
    let work = work.into_inner();
    let failed_panes = work.failed;
    let missing_workspace_pane_ids = work.missing_workspace;

    lifecycle_log::record(
        state,
        lifecycle_log::LifecycleEvent::RestoreFinished {
            saved_panes: pane_count,
            failed_panes: failed_panes.iter().map(|(pane_id, _)| pane_id.0).collect(),
        },
    );
    if failed_panes.is_empty() {
        tracing::info!(
            "restored {pane_count} pane(s) from crash-recovery snapshot for session {:?}",
            state.session_name
        );
    } else {
        // Failed panes keep their tree node, journal, close preference and
        // saved command. They are never dropped: the snapshot keeps them
        // exactly as loaded and the retry task starts them later.
        tracing::warn!(
            "restored {} of {pane_count} pane(s) from crash-recovery snapshot for session {:?}; \
             {} could not start and are kept for retry: {failed_panes:?}",
            pane_count - failed_panes.len(),
            state.session_name,
            failed_panes.len()
        );
        state.events.publish(ilium_ipc::ServerEvent::Error {
            message: unrestored::failure_summary(pane_count, &failed_panes),
        });
        unrestored::spawn_retry_task(state);
    }

    let persisted_monitor_count = persisted_progress_monitors.len();
    let mut restored_monitor_count = 0_usize;
    for persisted_monitor in persisted_progress_monitors {
        let pane_id = persisted_monitor.pane_id;
        if failed_panes.iter().any(|(failed, _)| *failed == pane_id) {
            // Keep the monitor with the unrestored pane; it is registered
            // again once the pane starts.
            let mut panes = state.panes.write().await;
            if let Some(pane::PaneResource::Unrestored(unrestored)) = panes.get_mut(&pane_id) {
                unrestored.progress_monitors.push(persisted_monitor);
            }
            continue;
        }
        if missing_workspace_pane_ids.contains(&pane_id) {
            let mut panes = state.panes.write().await;
            if let Some(pane::PaneResource::Terminal(runtime)) = panes.get_mut(&pane_id) {
                runtime.deferred_progress_monitors.push(persisted_monitor);
            }
            continue;
        }
        match ipc::handlers::restore_persisted_progress_monitor(state, persisted_monitor).await {
            Ok(()) => restored_monitor_count += 1,
            Err(error) => {
                tracing::warn!(
                    "progress monitor for pane {pane_id:?} was not restored conservatively: \
                     {error}"
                );
                // The in-memory state intentionally omitted this stale or
                // invalid record; make the next snapshot remove it on disk as
                // well instead of retrying the same unsafe restore forever.
                state.request_snapshot_save();
            }
        }
    }
    if persisted_monitor_count > 0 {
        tracing::info!(
            "restored {restored_monitor_count} of {persisted_monitor_count} persisted progress \
             monitor(s) for session {:?}",
            state.session_name
        );
    }

    // The replaced tree may carry scheduled pane inputs restored from disk.
    // `scheduled_input::run` only rescans its nearest deadline on this
    // signal or its own timer firing; a restore reached through
    // `handle_session_recovery_resolution` (after the executor already
    // started against an empty tree under `AskBeforeRestore`) would
    // otherwise leave every restored countdown parked forever. Deferred
    // until every pane above has finished (attempting) respawn so an
    // already-due schedule cannot race the executor into finding no
    // registered pane to write to yet.
    state.scheduled_input_changed.notify_one();
    if let Some(phase) = &startup {
        phase.finish().await;
    }
}

struct RestorePaneWork {
    pending: std::vec::IntoIter<persistence::PaneSnapshot>,
    completed: usize,
    failed: Vec<(ilium_core::NodeId, String)>,
    missing_workspace: Vec<ilium_core::NodeId>,
}

async fn restore_pane_lane(
    state: &Arc<ServerState>,
    work: &tokio::sync::Mutex<RestorePaneWork>,
    startup: Option<&startup_progress::Phase>,
    pane_count: usize,
) {
    loop {
        let (pane_snapshot, completed) = {
            let mut work = work.lock().await;
            let Some(pane_snapshot) = work.pending.next() else {
                break;
            };
            (pane_snapshot, work.completed)
        };
        let node_id = pane_snapshot.node_id;
        if let Some(phase) = startup {
            phase
                .publish_pane(state, node_id, completed, pane_count)
                .await;
        }
        let outcome = start_snapshot_pane(state, node_id, pane_snapshot.kind).await;
        match &outcome {
            SnapshotPaneStart::Started { .. } => {
                let _ = crate::agent_debug::record(
                    state,
                    node_id,
                    ilium_agent_debug::AgentDebugSource::Persistence,
                    ilium_agent_debug::AgentDebugEventDraft::information(
                        ilium_agent_debug::AgentDebugEventKind::PaneRestored,
                        "Pane restored from the project session snapshot",
                    ),
                )
                .await;
            }
            SnapshotPaneStart::Failed(reason) => {
                tracing::warn!(pane_id = node_id.0, %reason, "failed to start pane from crash-recovery snapshot; keeping it for retry");
                unrestored::record_start_failure(state, node_id, reason).await;
            }
            SnapshotPaneStart::Removed => {}
        }
        let mut work = work.lock().await;
        work.completed += 1;
        match outcome {
            SnapshotPaneStart::Started {
                missing_workspace: true,
            } => work.missing_workspace.push(node_id),
            SnapshotPaneStart::Failed(reason) => work.failed.push((node_id, reason)),
            SnapshotPaneStart::Started {
                missing_workspace: false,
            }
            | SnapshotPaneStart::Removed => {}
        }
    }
}

/// Outcome of starting one saved pane.
pub(crate) enum SnapshotPaneStart {
    /// The pane now has a live resource. `missing_workspace` means its saved
    /// worktree was gone and a project-root shell holds the original command.
    Started { missing_workspace: bool },
    /// A concurrent request removed the pane's tree node.
    Removed,
    /// Starting failed; the pane stays registered as unrestored.
    Failed(String),
}

/// Starts one saved pane in its saved location. Used by the startup restore
/// and by the unrestored-pane retry task, so both follow identical rules.
pub(crate) async fn start_snapshot_pane(
    state: &Arc<ServerState>,
    node_id: ilium_core::NodeId,
    kind: pane::PaneSnapshotKind,
) -> SnapshotPaneStart {
    // An empty saved directory means "not recorded": use the project root.
    let (saved_location, project_root) = {
        let tree = state.tree.read().await;
        (
            tree.pane_workspace(node_id).map(|workspace| {
                (
                    tree.pane_cwd(node_id)
                        .filter(|cwd| !cwd.as_os_str().is_empty())
                        .map(std::path::Path::to_path_buf),
                    workspace.clone(),
                )
            }),
            tree.project_path_for(node_id)
                .filter(|path| !path.as_os_str().is_empty())
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| state.session_cwd.clone()),
        )
    };
    let (kind, cwd, deferred_workspace) = match (saved_location, kind) {
        (Some((Some(saved_cwd), workspace)), pane::PaneSnapshotKind::Terminal(origin)) => {
            let target = match state.execution.get() {
                Some(execution) => {
                    workspace::restore_target(&execution.client, &saved_cwd, &workspace).await
                }
                None => {
                    workspace::RestoreTarget::Missing("execution service is unavailable".into())
                }
            };
            match target {
                workspace::RestoreTarget::Ready => {
                    (pane::PaneSnapshotKind::Terminal(origin), saved_cwd, None)
                }
                workspace::RestoreTarget::Missing(reason) => {
                    tracing::warn!(pane_id = node_id.0, %reason, "saved worktree is unavailable; restoring a safe project-root shell");
                    state.broadcast(ilium_ipc::ServerEvent::Error {
                        message: format!(
                            "Pane {node_id:?} worktree is unavailable; its original command and queued input were held: {reason}"
                        ),
                    });
                    let mut tree = state.tree.write().await;
                    let _ = tree.set_pane_status(node_id, ilium_core::PaneStatus::PlainShell);
                    (
                        pane::PaneSnapshotKind::Terminal(pane::TerminalOrigin::PlainShell),
                        project_root.clone(),
                        Some((origin, reason)),
                    )
                }
            }
        }
        (Some((None, _)), pane::PaneSnapshotKind::Terminal(origin)) => {
            let reason = "saved worktree pane has no launch directory".to_string();
            let mut tree = state.tree.write().await;
            let _ = tree.set_pane_status(node_id, ilium_core::PaneStatus::PlainShell);
            (
                pane::PaneSnapshotKind::Terminal(pane::TerminalOrigin::PlainShell),
                project_root.clone(),
                Some((origin, reason)),
            )
        }
        (_, kind) => {
            let saved_cwd = {
                let tree = state.tree.read().await;
                tree.pane_cwd(node_id)
                    .filter(|cwd| !cwd.as_os_str().is_empty())
                    .map(std::path::Path::to_path_buf)
            };
            match saved_cwd {
                Some(saved_cwd) if saved_cwd.is_dir() => (kind, saved_cwd, None),
                // A shell or editor loses nothing by opening at the project
                // root when its old directory is gone.
                Some(_)
                    if matches!(
                        kind,
                        pane::PaneSnapshotKind::Editor { .. }
                            | pane::PaneSnapshotKind::Terminal(pane::TerminalOrigin::PlainShell)
                    ) =>
                {
                    (kind, project_root, None)
                }
                // An agent resumes by directory, so a different directory
                // would silently start the wrong conversation. Keep it.
                Some(saved_cwd) => {
                    return SnapshotPaneStart::Failed(format!(
                        "launch directory {} does not exist",
                        saved_cwd.display()
                    ));
                }
                None => (kind, project_root, None),
            }
        }
    };
    let missing_workspace = deferred_workspace.is_some();
    let spawn_result = match deferred_workspace {
        Some(deferred) => {
            ipc::handlers::spawn_and_register_pane_with_deferred_workspace(
                state,
                node_id,
                kind,
                &cwd,
                Some(deferred),
                None,
            )
            .await
        }
        None => {
            ipc::handlers::spawn_and_register_pane_in_directory(state, node_id, kind, &cwd).await
        }
    };
    match spawn_result {
        Ok(()) => {
            state.clear_blocking_error(Some(node_id), "launch");
            SnapshotPaneStart::Started { missing_workspace }
        }
        Err(ipc::handlers::RegisterPaneError::Spawn(error)) => {
            SnapshotPaneStart::Failed(error.to_string())
        }
        Err(ipc::handlers::RegisterPaneError::Admission(reason)) => {
            SnapshotPaneStart::Failed(reason)
        }
        Err(ipc::handlers::RegisterPaneError::NodeRemoved(_)) => {
            // Admission refuses without removing a node that still has a
            // registered (unrestored) resource; only a real removal is final.
            if state.tree.read().await.get(node_id).is_some() {
                SnapshotPaneStart::Failed(format!(
                    "launch directory {} was refused or changed during admission",
                    cwd.display()
                ))
            } else {
                SnapshotPaneStart::Removed
            }
        }
    }
}

/// End-to-end test of the crash-recovery restore path: writes a
/// [`persistence::SessionSnapshot`] fixture straight to a tempdir path (no
/// dependency on `persistence::save_snapshot`'s own atomic-write plumbing,
/// which is already covered by `persistence`'s own tests), points a real
/// [`run`] at that path, and asserts over the wire (via `ilium-ipc`, the
/// same way an attached client would) that the restored tree matches the
/// fixture *and* that the restored terminal pane has a live pty behind it,
/// not just a tree node. Lives here rather than in `tests/` because it
/// needs to construct `persistence::SessionSnapshot`/`pane::PaneSnapshotKind`
/// directly, and both are crate-private (see this crate's module docs on
/// why the client/server boundary only ever goes through `ilium-ipc`).
#[cfg(test)]
mod restore_tests {

    /// Every node's identity, parentage, name, and kind, in a stable order.
    ///
    /// Deliberately excludes activity revisions: they are runtime counters that
    /// advance whenever a restored pane's process writes anything, which is not
    /// something a snapshot can or should promise.
    fn tree_structure(tree: &ilium_core::Tree) -> Vec<String> {
        fn walk(tree: &ilium_core::Tree, id: ilium_core::NodeId, into: &mut Vec<String>) {
            if let Some(node) = tree.get(id) {
                into.push(format!(
                    "{:?} parent={:?} name={:?} kind={:?}",
                    node.id,
                    node.parent,
                    node.name,
                    std::mem::discriminant(&node.kind)
                ));
            }
            for child in tree.children_of(id).unwrap_or(&[]) {
                walk(tree, *child, into);
            }
        }
        let mut structure = Vec::new();
        walk(tree, ilium_core::ROOT_ID, &mut structure);
        structure
    }

    /// A command that stays alive and prints nothing, spelled per platform.
    ///
    /// These fixtures need a pane whose process keeps running until the test
    /// kills it *and* produces no output, because output advances the pane's
    /// activity revision and the restored tree then no longer equals the saved
    /// one. `cat` gives both properties on Unix. Windows has no `cat`; `more`
    /// exits immediately with nothing to page, and a bare `pause` prints
    /// "Press any key to continue", so the prompt is discarded.
    fn long_running_pane_command() -> String {
        if cfg!(windows) { "findstr x" } else { "cat" }.to_string()
    }

    use std::path::PathBuf;
    use std::time::Duration;

    use ilium_core::{PaneContentKind, Tree, ROOT_ID};
    use ilium_ipc::{read_frame, write_frame, ClientRequest, ServerEvent};
    use ilium_transport::SessionStream;

    use super::*;
    use crate::pane::{PaneSnapshotKind, TerminalOrigin};
    use crate::persistence::{PaneSnapshot, SessionSnapshot};

    #[tokio::test]
    async fn missing_worktree_restores_shell_without_running_saved_command() {
        let directory = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "missing-worktree-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("session.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Pane admission runs repository probes on the execution service, so a
        // fixture without one would have every spawn rejected and its node removed.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());
        let project_root = ilium_platform::paths::canonicalize(directory.path())
            .expect("canonical fixture root")
            .join("nested-project");
        std::fs::create_dir(&project_root).unwrap();
        let mut tree = Tree::new();
        let project = tree.add_project(project_root.clone()).unwrap();
        let group = tree.add_group(project, "work").unwrap();
        let pane_id = tree
            .add_pane(group, "Saved agent", PaneContentKind::Terminal)
            .unwrap();
        let missing_root = directory.path().join("removed-worktree");
        tree.set_pane_launch_cwd(pane_id, missing_root.clone())
            .unwrap();
        tree.set_pane_workspace(
            pane_id,
            Some(ilium_core::PaneWorkspace {
                workspace_id: Some("removed-worktree".into()),
                repo_common_dir: directory.path().join("repo/.git"),
                worktree_root: missing_root,
                branch: "agent/saved".into(),
                base_ref: "main".into(),
                base_commit: "0123456789012345678901234567890123456789".into(),
                created_by_ilium: true,
                created_at_unix: 1,
            }),
        )
        .unwrap();
        let scheduled = ilium_core::ScheduledPaneInput {
            execute_at_unix_millis: 1,
            text: "must stay queued".into(),
            send_enter: true,
        };
        tree.schedule_pane_input(pane_id, scheduled.clone())
            .unwrap();
        let original = TerminalOrigin::Command("printf 'unsafe-original-command'".into());
        let persisted_monitor = crate::persistence::PersistedProgressMonitor {
            pane_id,
            command: "printf 'should-not-probe'".into(),
            interval_seconds: 15,
            latest_progress: ilium_core::PaneProgress::new(
                41,
                ilium_core::ProgressTaskReport::new(
                    "saved-job".into(),
                    ilium_core::ProgressTaskStatus::Running,
                    35.0,
                    "saved work".into(),
                    String::new(),
                    None,
                )
                .unwrap(),
                1_700_000_000_000,
            )
            .unwrap(),
            result_delivery: crate::persistence::PersistedProgressDeliveryState::NotQueued,
        };
        restore_snapshot_data(
            &state,
            SessionSnapshot {
                version: 3,
                tree,
                panes: vec![PaneSnapshot {
                    node_id: pane_id,
                    kind: PaneSnapshotKind::Terminal(original.clone()),
                }],
                agent_debug_logs: Vec::new(),
                progress_monitors: vec![persisted_monitor.clone()],
                workspace_close_preferences: Vec::new(),
                recaps: Vec::new(),
            },
        )
        .await;

        let panes = state.panes.read().await;
        let Some(crate::pane::PaneResource::Terminal(runtime)) = panes.get(&pane_id) else {
            panic!("missing worktree must retain a live fallback shell");
        };
        assert_eq!(runtime.origin, TerminalOrigin::PlainShell);
        assert_eq!(runtime.deferred_workspace_origin, Some(original));
        assert!(runtime.missing_workspace.is_some());
        assert_eq!(
            runtime.deferred_progress_monitors,
            vec![persisted_monitor.clone()]
        );
        drop(panes);
        assert_eq!(
            state
                .last_terminal_working_directory
                .lock()
                .await
                .as_deref(),
            Some(project_root.as_path())
        );
        let tree = state.tree.read().await;
        assert_eq!(
            tree.scheduled_pane_inputs().next(),
            Some((pane_id, &scheduled))
        );
        drop(tree);
        let result = crate::ipc::handlers::submit_terminal_text(
            &state,
            pane_id,
            "must not deliver",
            ilium_ipc::PromptSubmissionSource::ScheduledInput,
        )
        .await;
        assert!(result.unwrap_err().contains("automated input was held"));

        crate::persistence::save_snapshot(&state).await.unwrap();
        let saved = crate::persistence::load_snapshot(&directory.path().join("snapshot.json"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.progress_monitors, vec![persisted_monitor]);
        assert!(matches!(
            &saved.panes[0].kind,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(command))
                if command == "printf 'unsafe-original-command'"
        ));

        let resource = state.panes.write().await.remove(&pane_id).unwrap();
        crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
    }

    #[tokio::test]
    async fn restore_starts_terminals_under_unusable_git_metadata() {
        let directory = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "admission-reason-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("session.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Pane admission runs repository probes on the execution service, so a
        // fixture without one would have every spawn rejected and its node removed.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());
        std::fs::write(directory.path().join(".git"), "invalid gitfile\n").unwrap();
        let pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree.add_group(ROOT_ID, "work").unwrap();
            tree.add_pane(group, "Saved", PaneContentKind::Terminal)
                .unwrap()
        };
        let result = start_snapshot_pane(
            &state,
            pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await;
        // A corrupt gitfile cannot describe a managed checkout, so the saved
        // terminal still acquires a PTY instead of failing every restore.
        assert!(matches!(result, SnapshotPaneStart::Started { .. }));
        let resource = state.panes.write().await.remove(&pane_id).unwrap();
        crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
        // An empty ancestor .git directory is not a repository to Git. It
        // must not prevent an ordinary saved terminal from acquiring a PTY.
        std::fs::remove_file(directory.path().join(".git")).unwrap();
        std::fs::create_dir(directory.path().join(".git")).unwrap();
        let launch = directory.path().join("project");
        std::fs::create_dir(&launch).unwrap();
        let pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree.add_group(ROOT_ID, "ordinary project").unwrap();
            let pane_id = tree
                .add_pane(group, "Saved", PaneContentKind::Terminal)
                .unwrap();
            tree.set_pane_launch_cwd(
                pane_id,
                ilium_platform::paths::canonicalize(&launch).unwrap(),
            )
            .unwrap();
            pane_id
        };
        let result = start_snapshot_pane(
            &state,
            pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await;
        assert!(matches!(result, SnapshotPaneStart::Started { .. }));
        let resource = state.panes.write().await.remove(&pane_id).unwrap();
        assert!(matches!(&resource, crate::pane::PaneResource::Terminal(_)));
        crate::ipc::handlers::teardown_pane_resource(pane_id, resource);

        // A repository whose `core.worktree` points elsewhere (a config repo
        // tracking another folder) used to fail this restore every 5 minutes.
        std::fs::remove_dir(directory.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("work tree elsewhere");
        for arguments in [
            vec!["init", "-q"],
            vec![
                "config",
                "core.worktree",
                elsewhere.path().to_str().unwrap(),
            ],
        ] {
            let status = std::process::Command::new("git")
                .args(&arguments)
                .current_dir(directory.path())
                .status()
                .expect("run git");
            assert!(status.success(), "{arguments:?}");
        }
        let pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree.add_group(ROOT_ID, "config repo").unwrap();
            let pane_id = tree
                .add_pane(group, "Saved", PaneContentKind::Terminal)
                .unwrap();
            tree.set_pane_launch_cwd(
                pane_id,
                ilium_platform::paths::canonicalize(&launch).unwrap(),
            )
            .unwrap();
            pane_id
        };
        let result = start_snapshot_pane(
            &state,
            pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await;
        assert!(matches!(result, SnapshotPaneStart::Started { .. }));
        let resource = state.panes.write().await.remove(&pane_id).unwrap();
        crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
    }

    #[tokio::test]
    async fn restore_starts_an_unrelated_pane_while_repository_admission_is_held() {
        let directory = tempfile::tempdir().expect("create isolated session");
        let repository = directory.path().join("repository");
        let unrelated = directory.path().join("unrelated");
        std::fs::create_dir(&repository).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repository)
            .status()
            .unwrap()
            .success());
        let repository = ilium_platform::paths::canonicalize(&repository).unwrap();
        let unrelated = ilium_platform::paths::canonicalize(&unrelated).unwrap();
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "independent-restore-test".into(),
            session_cwd: unrelated.clone(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("session.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().unwrap())
            .is_ok());
        let repository_lock = state
            .workspace_repository_lock(&repository.join(".git"))
            .await;
        let held = repository_lock.lock().await;
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let blocked: Vec<_> = (0..4)
            .map(|index| {
                tree.add_pane(
                    group,
                    format!("Repository {index}"),
                    PaneContentKind::Terminal,
                )
                .unwrap()
            })
            .collect();
        let healthy = tree
            .add_pane(group, "Unrelated", PaneContentKind::Terminal)
            .unwrap();
        for &pane_id in &blocked {
            tree.set_pane_launch_cwd(pane_id, repository.clone())
                .unwrap();
        }
        tree.set_pane_launch_cwd(healthy, unrelated).unwrap();
        let snapshot = SessionSnapshot {
            version: 3,
            tree,
            panes: blocked
                .iter()
                .copied()
                .chain(std::iter::once(healthy))
                .map(|node_id| PaneSnapshot {
                    node_id,
                    kind: PaneSnapshotKind::Terminal(TerminalOrigin::Command(
                        long_running_pane_command(),
                    )),
                })
                .collect(),
            agent_debug_logs: Vec::new(),
            progress_monitors: Vec::new(),
            workspace_close_preferences: Vec::new(),
            recaps: Vec::new(),
        };
        let restore_state = Arc::clone(&state);
        let restore =
            tokio::spawn(async move { restore_snapshot_data(&restore_state, snapshot).await });
        let independent = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    state.panes.read().await.get(&healthy),
                    Some(crate::pane::PaneResource::Terminal(_))
                ) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        drop(held);
        tokio::time::timeout(Duration::from_secs(15), restore)
            .await
            .unwrap()
            .unwrap();
        let mut panes = state.panes.write().await;
        for pane_id in blocked.into_iter().chain(std::iter::once(healthy)) {
            if let Some(resource) = panes.remove(&pane_id) {
                crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
            }
        }
        assert!(
            independent,
            "an unrelated pane must start while repository admission is blocked"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_restore_does_not_starve_native_spawn_admission() {
        let directory = tempfile::tempdir().unwrap();
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "concurrent-spawn-admission".into(),
            session_cwd: ilium_platform::paths::canonicalize(directory.path()).unwrap(),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("session.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().unwrap())
            .is_ok());
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane_ids: Vec<_> = (0..8)
            .map(|index| {
                tree.add_pane(group, format!("pane {index}"), PaneContentKind::Terminal)
                    .unwrap()
            })
            .collect();
        let snapshot = SessionSnapshot {
            version: 3,
            tree,
            panes: pane_ids
                .iter()
                .copied()
                .map(|node_id| PaneSnapshot {
                    node_id,
                    kind: PaneSnapshotKind::Terminal(TerminalOrigin::Command(
                        long_running_pane_command(),
                    )),
                })
                .collect(),
            agent_debug_logs: Vec::new(),
            progress_monitors: Vec::new(),
            workspace_close_preferences: Vec::new(),
            recaps: Vec::new(),
        };
        let restore_state = Arc::clone(&state);
        let mut restore =
            tokio::spawn(async move { restore_snapshot_data(&restore_state, snapshot).await });
        let completed = tokio::time::timeout(Duration::from_secs(5), &mut restore)
            .await
            .is_ok();
        if !completed {
            restore.abort();
            let _ = restore.await;
        }
        state.stop_unrestored_retry_task();
        let mut panes = state.panes.write().await;
        let started = pane_ids
            .iter()
            .filter(|id| matches!(panes.get(id), Some(crate::pane::PaneResource::Terminal(_))))
            .count();
        for pane_id in pane_ids {
            if let Some(resource) = panes.remove(&pane_id) {
                crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
            }
        }
        assert!(
            completed,
            "eight ordinary panes must not starve each other's spawn admission"
        );
        assert_eq!(
            started, 8,
            "every saved pane must start without admission timeout"
        );
    }

    /// A saved pane that cannot start must never be deleted by the restore:
    /// it keeps its tree node, is held as an unrestored placeholder, and the
    /// next snapshot still carries its original command for a later retry.
    #[tokio::test]
    async fn failed_pane_start_keeps_the_saved_pane_and_its_command() {
        let directory = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "failed-start-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("session.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Pane admission runs repository probes on the execution service, so a
        // fixture without one would have every spawn rejected and its node removed.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let failing_pane = tree
            .add_pane(group, "Saved agent", PaneContentKind::Terminal)
            .unwrap();
        // Pane admission refuses a launch directory that is not its own
        // canonical spelling (macOS /var -> /private/var, Windows verbatim
        // prefix), so the directory that is created later must be canonical.
        let deleted_directory = ilium_platform::paths::canonicalize(directory.path())
            .expect("canonical test launch directory")
            .join("deleted-directory");
        tree.set_pane_launch_cwd(failing_pane, deleted_directory.clone())
            .unwrap();
        let healthy_pane = tree
            .add_pane(group, "Healthy", PaneContentKind::Terminal)
            .unwrap();
        let original = TerminalOrigin::Command("codex resume 'saved-conversation'".into());
        restore_snapshot_data(
            &state,
            SessionSnapshot {
                version: 3,
                tree,
                panes: vec![
                    PaneSnapshot {
                        node_id: failing_pane,
                        kind: PaneSnapshotKind::Terminal(original.clone()),
                    },
                    PaneSnapshot {
                        node_id: healthy_pane,
                        kind: PaneSnapshotKind::Terminal(TerminalOrigin::Command(
                            long_running_pane_command(),
                        )),
                    },
                ],
                agent_debug_logs: Vec::new(),
                progress_monitors: Vec::new(),
                workspace_close_preferences: Vec::new(),
                recaps: Vec::new(),
            },
        )
        .await;

        assert!(
            state.tree.read().await.get(failing_pane).is_some(),
            "a pane that failed to start must keep its tree node"
        );
        {
            let panes = state.panes.read().await;
            let Some(crate::pane::PaneResource::Unrestored(unrestored)) = panes.get(&failing_pane)
            else {
                panic!("a pane that failed to start must be held as unrestored");
            };
            assert_eq!(
                unrestored.kind,
                PaneSnapshotKind::Terminal(original.clone())
            );
            assert_eq!(unrestored.attempts, 1);
            assert!(
                unrestored
                    .failure
                    .as_deref()
                    .is_some_and(|failure| failure.contains("does not exist")),
                "{:?}",
                unrestored.failure
            );
            assert!(matches!(
                panes.get(&healthy_pane),
                Some(crate::pane::PaneResource::Terminal(_))
            ));
        }
        let attached = crate::ipc::handlers::initial_state_events(&state, false, false).await;
        assert!(
            attached.iter().any(|event| matches!(event,
                ilium_ipc::ServerEvent::BlockingErrorsSnapshot { errors }
                    if errors.iter().any(|error| error.node_id == Some(failing_pane)
                        && error.operation == "launch" && error.message.contains("does not exist"))
            )),
            "reattaching must retain a failed saved pane's real reason"
        );
        let input = crate::ipc::handlers::submit_terminal_text(
            &state,
            failing_pane,
            "hello",
            ilium_ipc::PromptSubmissionSource::ScheduledInput,
        )
        .await;
        assert!(
            input.is_err(),
            "input to an unrestored pane must be refused"
        );

        crate::persistence::save_snapshot(&state).await.unwrap();
        let saved = crate::persistence::load_snapshot(&directory.path().join("snapshot.json"))
            .await
            .unwrap()
            .unwrap();
        let saved_kind = saved
            .panes
            .iter()
            .find(|pane| pane.node_id == failing_pane)
            .map(|pane| pane.kind.clone());
        assert_eq!(saved_kind, Some(PaneSnapshotKind::Terminal(original)));
        assert!(saved.tree.get(failing_pane).is_some());

        state.stop_unrestored_retry_task();
        std::fs::create_dir(&deleted_directory).unwrap();
        let recovered = start_snapshot_pane(
            &state,
            failing_pane,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await;
        assert!(matches!(recovered, SnapshotPaneStart::Started { .. }));
        assert!(!state
            .blocking_errors_snapshot()
            .iter()
            .any(|error| error.node_id == Some(failing_pane) && error.operation == "launch"));
        let attached = crate::ipc::handlers::initial_state_events(&state, false, false).await;
        assert!(
            attached.iter().any(|event| matches!(event,
                ilium_ipc::ServerEvent::BlockingErrorsSnapshot { errors } if errors.is_empty()
            )),
            "recovered panes must replay an empty authoritative error snapshot"
        );

        let mut panes = state.panes.write().await;
        for pane_id in [failing_pane, healthy_pane] {
            if let Some(resource) = panes.remove(&pane_id) {
                crate::ipc::handlers::teardown_pane_resource(pane_id, resource);
            }
        }
    }

    /// Mirrors `ilium-server/tests/smoke.rs`'s helper of the same name --
    /// binding a UDS socket is not instant, and a fixed sleep would be
    /// either flaky (too short) or slow (long enough to never flake).
    async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Mirrors `ilium-server/tests/smoke.rs`'s helper of the same name --
    /// reads frames until one matches `predicate`, so an interleaved,
    /// unrelated broadcast can never make this a flaky "next frame must
    /// match" assertion.
    async fn expect_event(
        stream: &mut SessionStream,
        timeout: Duration,
        predicate: impl Fn(&ServerEvent) -> bool,
    ) -> ServerEvent {
        // Kept outside the future so a timeout can still report what arrived.
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let observed_in_loop = std::sync::Arc::clone(&observed);
        tokio::time::timeout(timeout, async move {
            loop {
                let event: ServerEvent = read_frame(stream).await.expect("read a server event");
                if let Ok(mut seen) = observed_in_loop.lock() {
                    seen.push(format!("{event:?}").chars().take(200).collect());
                }
                if predicate(&event) {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            // "No matching event" describes the symptom; what the server did
            // send usually names the cause.
            let seen = observed
                .lock()
                .map(|seen| {
                    if seen.is_empty() {
                        "(none)".to_string()
                    } else {
                        seen.join("\n  ")
                    }
                })
                .unwrap_or_else(|_| "(unavailable)".to_string());
            panic!("timed out waiting for the expected server event\nevents received:\n  {seen}")
        })
    }

    #[tokio::test]
    async fn startup_respawns_panes_from_a_crash_recovery_snapshot() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let project_dir = ilium_platform::paths::canonicalize(dir.path())
            .expect("canonical restore fixture directory");
        let socket_path = project_dir.join("restore-test.sock");
        let snapshot_path = project_dir
            .join(".ilium")
            .join("sessions")
            .join("restore-test.json");

        // The tree a previous, now-dead server process would have
        // persisted: one group holding a terminal pane and an editor pane.
        // `cat` (not `$SHELL`/a login shell) is the terminal's command so
        // this test proves a real pty round-trip without depending on any
        // particular shell's prompt/echo behavior -- only that bytes
        // written to it come back out, exactly like
        // `ilium-pty/tests/pty_integration.rs`'s own `cat` tests.
        let mut tree = Tree::new();
        let project = tree
            .ensure_launch_project(ilium_platform::paths::canonicalize(dir.path()).unwrap())
            .expect("snapshot fixture accepts its launch project");
        let group = tree.add_group(project, "restored").unwrap();
        let terminal_pane_id = tree
            .add_pane(group, "cat", PaneContentKind::Terminal)
            .unwrap();
        let editor_pane_id = tree
            .add_pane(group, "restored-notes.md", PaneContentKind::Editor)
            .unwrap();
        let mut persisted_debug_log = ilium_agent_debug::PaneDebugLog::default();
        let _ = persisted_debug_log.append(
            1_700_000_000_000,
            ilium_agent_debug::AgentDebugSource::Pty,
            ilium_agent_debug::AgentDebugContext::default(),
            ilium_agent_debug::AgentDebugEventDraft::information(
                ilium_agent_debug::AgentDebugEventKind::PromptSubmitted,
                "Prompt captured before restart",
            )
            .with_fields(vec![ilium_agent_debug::AgentDebugField::sensitive(
                "submitted input",
                "persist this exact prompt",
            )]),
        );

        let snapshot = SessionSnapshot {
            version: 1,
            tree: tree.clone(),
            panes: vec![
                PaneSnapshot {
                    node_id: terminal_pane_id,
                    kind: PaneSnapshotKind::Terminal(TerminalOrigin::Command(
                        long_running_pane_command(),
                    )),
                },
                PaneSnapshot {
                    node_id: editor_pane_id,
                    kind: PaneSnapshotKind::Editor {
                        path: Some(PathBuf::from("/tmp/restored-notes.md")),
                    },
                },
            ],
            agent_debug_logs: vec![crate::agent_debug::PaneDebugLogSnapshot {
                pane_id: terminal_pane_id,
                log: persisted_debug_log,
            }],
            progress_monitors: Vec::new(),
            workspace_close_preferences: Vec::new(),
            recaps: Vec::new(),
        };
        let json = serde_json::to_vec_pretty(&snapshot).expect("serialize snapshot fixture");
        tokio::fs::create_dir_all(snapshot_path.parent().expect("snapshot parent"))
            .await
            .expect("create snapshot directory");
        tokio::fs::write(&snapshot_path, &json)
            .await
            .expect("write snapshot fixture");

        let options = ServerOptions {
            resource_catalog_path: None,
            polling_paths: None,
            session_name: "restore-test".to_string(),
            socket_path: socket_path.clone(),
            snapshot_path: snapshot_path.clone(),
            ready_log_metadata: None,
            session_cwd: ilium_platform::paths::canonicalize(dir.path())
                .expect("canonical test launch directory"),
            home_dir: dir.path().to_path_buf(),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: ilium_sound::SoundSettings::default(),
            sound_config_path: None,
            sound_player: Arc::new(NoopSoundPlayer),
            custom_signatures: Vec::new(),
            session_recovery: SessionRecoveryConfig::RestoreAutomatically,
            agent_debug_menu_enabled: true,
            http_api: HttpApiConfig { port: 0 },
            progress_monitor_enabled: true,
            session_backups_enabled: true,
        };
        let server_task = tokio::spawn(async move {
            let result = run(options).await;
            if let Err(error) = &result {
                eprintln!("ilium-server run() exited with an error: {error}");
            }
            result
        });

        // Liveness, not a filesystem check: a Windows session endpoint is a named
        // pipe with no file to appear, so `Path::exists` would wait forever there.
        let bound = wait_until(
            || SessionEndpoint::from_path(&socket_path).probe_liveness() == Liveness::Live,
            Duration::from_secs(5),
        )
        .await;
        assert!(bound, "server did not bind its socket in time");

        let mut client = SessionEndpoint::from_path(&socket_path)
            .connect()
            .await
            .expect("connect to the session socket");
        write_frame(
            &mut client,
            &ClientRequest::Attach {
                session: "restore-test".to_string(),
                hello: Default::default(),
            },
        )
        .await
        .expect("write Attach request");

        // Live broadcasts (for example detection evidence of a freshly
        // restored pane) may legitimately reach the connection before its
        // Attach reply, so wait for the snapshot rather than the next frame.
        let event = expect_event(&mut client, Duration::from_secs(5), |event| {
            matches!(event, ServerEvent::PaneStateSnapshot { .. })
        })
        .await;
        let ServerEvent::PaneStateSnapshot {
            tree: restored_tree,
            ..
        } = event
        else {
            panic!("expected PaneStateSnapshot on attach, got {event:?}");
        };
        // Binding the endpoint precedes startup backup capture; a completed
        // Attach proves capture and restoration have finished.
        let backup_directory = snapshot_path
            .parent()
            .and_then(|path| path.parent())
            .expect("project .ilium directory")
            .join("backups")
            .join("restore-test");
        // The socket is live before startup writes its backup (`run` binds the
        // listener first, then captures the backup), so wait for the backup
        // instead of reading the directory the moment the socket answers.
        let backup_written = wait_until(
            || {
                std::fs::read_dir(&backup_directory)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false)
            },
            Duration::from_secs(5),
        )
        .await;
        assert!(
            backup_written,
            "server did not write its startup backup in time"
        );
        let backups = std::fs::read_dir(&backup_directory)
            .expect("read startup backup directory")
            .map(|entry| entry.expect("backup entry").path())
            .collect::<Vec<_>>();
        assert_eq!(
            backups.len(),
            1,
            "startup must archive the pre-restore snapshot"
        );
        assert_eq!(
            tokio::fs::read(&backups[0])
                .await
                .expect("read startup backup bytes"),
            json,
            "startup backup must preserve the exact pre-normalization JSON"
        );
        // Structure, not runtime counters. Restoring a pane starts a real
        // process, and any byte it emits advances that node's activity
        // revision -- on Windows a console app cannot avoid it, because ConPTY
        // writes setup sequences the moment it starts. `cat` happens to stay
        // silent on Unix, so an exact comparison passed there by luck rather
        // than by contract. What the snapshot promises is the shape of the
        // tree.
        assert_eq!(
            tree_structure(&restored_tree),
            tree_structure(&tree),
            "the tree the server attaches with should match the saved snapshot's structure"
        );

        write_frame(
            &mut client,
            &ClientRequest::GetPaneDebugLog {
                pane_id: terminal_pane_id,
                after_sequence: None,
            },
        )
        .await
        .expect("request restored agent debug history");
        let debug_event = expect_event(&mut client, Duration::from_secs(5), |event| {
            matches!(
                event,
                ServerEvent::PaneDebugLogSnapshot {
                    pane_id,
                    entries,
                    ..
                } if *pane_id == terminal_pane_id
                    && entries.iter().any(|entry| {
                        entry.summary == "Prompt captured before restart"
                    })
            )
        })
        .await;
        let ServerEvent::PaneDebugLogSnapshot { entries, .. } = debug_event else {
            unreachable!("predicate only matches PaneDebugLogSnapshot");
        };
        assert!(entries.iter().any(|entry| {
            entry.fields.iter().any(|field| {
                field.label == "submitted input" && field.value == "persist this exact prompt"
            })
        }));

        // Prove the terminal pane is a live, respawned pty -- not just a
        // tree node -- by writing to it and reading its own bytes echoed
        // back as a `ScreenUpdate`.
        write_frame(
            &mut client,
            &ClientRequest::KeyInput {
                pane_id: terminal_pane_id,
                bytes: b"restore-marker\n".to_vec(),
                submission: None,
            },
        )
        .await
        .expect("write KeyInput request");

        // `expect_event`'s predicate already only returns once it has seen a
        // `ScreenUpdate` for this exact pane containing the marker, so
        // reaching this point (rather than the timeout panic inside
        // `expect_event`) *is* the assertion -- a further `matches!` on
        // `event` here would be a tautology.
        let _event = expect_event(&mut client, Duration::from_secs(5), |event| {
            matches!(
                event,
                ServerEvent::ScreenUpdate {
                    pane_id,
                    bytes,
                    ..
                }
                    if *pane_id == terminal_pane_id
                        && String::from_utf8_lossy(bytes).contains("restore-marker")
            )
        })
        .await;

        write_frame(&mut client, &ClientRequest::KillSession)
            .await
            .expect("write KillSession request");
        let result = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server did not exit after KillSession")
            .expect("server task panicked");
        assert!(
            result.is_ok(),
            "server should shut down cleanly after KillSession: {result:?}"
        );
    }

    /// Reproduces the `AskBeforeRestore` orphan-leak scenario directly
    /// against `restore_snapshot` (no socket needed): a pane gets
    /// registered in `state.panes`/`state.tree` -- exactly what a live
    /// client's `NewPane` request does while a recovery decision is still
    /// pending, see `crate::run`'s doc comment on
    /// `SessionRecoveryConfig::AskBeforeRestore` -- and then a snapshot
    /// that never knew about that pane overwrites the tree. Asserts the
    /// orphaned pane's registry entry (and therefore its pty child, reader
    /// thread, and forwarder task) does not survive the overwrite.
    #[tokio::test]
    async fn restore_snapshot_tears_down_a_pane_orphaned_by_the_tree_overwrite() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "orphan-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(dir.path())
                .expect("canonical test launch directory"),
            home_dir: dir.path().to_path_buf(),
            snapshot_path: dir.path().join("orphan-test.snapshot.json"),
            socket_path: dir.path().join("orphan-test.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Pane admission runs repository probes on the execution service, so a
        // fixture without one would have every spawn rejected and its node removed.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());

        let orphan_pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree
                .add_group(ROOT_ID, "leftover-group")
                .expect("add the soon-to-be-orphaned pane's parent group");
            tree.add_pane(group, "leftover", PaneContentKind::Terminal)
                .expect("add the soon-to-be-orphaned pane's tree node")
        };
        crate::ipc::handlers::spawn_and_register_pane(
            &state,
            orphan_pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await
        .expect("spawn the soon-to-be-orphaned pane's live pty");
        assert!(
            state.panes.read().await.contains_key(&orphan_pane_id),
            "test setup: the pane must be live before the overwrite it's meant to survive"
        );

        // The snapshot being restored predates the pane above entirely --
        // it was created after this snapshot was written to disk, during
        // the `AskBeforeRestore` window.
        let snapshot = SessionSnapshot {
            version: 1,
            tree: Tree::new(),
            panes: Vec::new(),
            agent_debug_logs: Vec::new(),
            progress_monitors: Vec::new(),
            workspace_close_preferences: Vec::new(),
            recaps: Vec::new(),
        };
        restore_snapshot_data(&state, snapshot).await;

        assert!(
            !state.panes.read().await.contains_key(&orphan_pane_id),
            "restore_snapshot must tear down a pane orphaned by the tree overwrite, not leak it"
        );
        assert!(
            state.tree.read().await.get(orphan_pane_id).is_none(),
            "the orphaned pane's node must not survive in the overwritten tree either"
        );
    }

    /// Reproduces the id-collision variant of the same `AskBeforeRestore`
    /// leak: the orphaned live pane and the incoming snapshot's tree both
    /// allocate node ids from their own independent `Tree::new()` counter
    /// (this process's live tree vs. the previous process's persisted
    /// tree), so it is pure coincidence whenever a node id in one also
    /// appears in the other. Before the fix this test guards, `restore_snapshot`
    /// mistook that coincidence for identity: it only tore down a
    /// pre-existing live pane whose id was entirely absent from
    /// `snapshot.tree`, so an orphaned pane whose id happened to collide
    /// with an unrelated *group* node in the snapshot was skipped by the
    /// sweep and left registered in `state.panes` forever -- unreachable by
    /// any later close, since `collect_pane_descendants` only ever returns
    /// pane nodes, never the group itself. Asserts the orphaned pane's
    /// registry entry does not survive the overwrite even though its id
    /// resolves to a live (group) node in the post-overwrite tree.
    #[tokio::test]
    async fn restore_snapshot_tears_down_an_orphaned_pane_whose_id_collides_with_a_snapshot_group()
    {
        let dir = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "collision-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(dir.path())
                .expect("canonical test launch directory"),
            home_dir: dir.path().to_path_buf(),
            snapshot_path: dir.path().join("collision-test.snapshot.json"),
            socket_path: dir.path().join("collision-test.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Pane admission runs repository probes on the execution service, so a
        // fixture without one would have every spawn rejected and its node removed.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());

        // Same shape as the plain orphan-teardown test above: one launch
        // project, one group, then one pane. The pane lands at `NodeId(3)`.
        let orphan_pane_id = {
            let mut tree = state.tree.write().await;
            let project = tree
                .project_ids()
                .into_iter()
                .next()
                .expect("fresh state has one launch project");
            let group = tree
                .add_group(project, "leftover-group")
                .expect("add the soon-to-be-orphaned pane's parent group");
            tree.add_pane(group, "leftover", PaneContentKind::Terminal)
                .expect("add the soon-to-be-orphaned pane's tree node")
        };
        crate::ipc::handlers::spawn_and_register_pane(
            &state,
            orphan_pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
        )
        .await
        .expect("spawn the soon-to-be-orphaned pane's live pty");
        assert!(
            state.panes.read().await.contains_key(&orphan_pane_id),
            "test setup: the pane must be live before the overwrite it's meant to survive"
        );

        // Independently allocates a project and two groups from its own
        // `Tree::new()` counter, so the second group lands on the exact same `NodeId` as
        // `orphan_pane_id` above -- by coincidence, not by any shared
        // history with the live tree.
        let mut snapshot_tree = Tree::new();
        let snapshot_project = snapshot_tree
            .ensure_launch_project(PathBuf::from("/tmp/snapshot-project"))
            .expect("snapshot tree accepts its project");
        let _first_group = snapshot_tree
            .add_group(snapshot_project, "a")
            .expect("add the snapshot's first group");
        let colliding_group = snapshot_tree
            .add_group(snapshot_project, "b")
            .expect("add the snapshot's second group, colliding with orphan_pane_id");
        assert_eq!(
            colliding_group, orphan_pane_id,
            "test setup: the snapshot group must land on the same id as the orphaned pane"
        );

        let snapshot = SessionSnapshot {
            version: 1,
            tree: snapshot_tree,
            panes: Vec::new(),
            agent_debug_logs: Vec::new(),
            progress_monitors: Vec::new(),
            workspace_close_preferences: Vec::new(),
            recaps: Vec::new(),
        };
        restore_snapshot_data(&state, snapshot).await;

        assert!(
            !state.panes.read().await.contains_key(&orphan_pane_id),
            "restore_snapshot must tear down an orphaned pane even when its id collides with an \
             unrelated node in the snapshot tree, not leak it"
        );
        assert!(
            state
                .tree
                .read()
                .await
                .get(orphan_pane_id)
                .is_some_and(|node| node.is_group()),
            "test setup: the colliding id must resolve to the snapshot's group node after the \
             overwrite, proving the teardown above did not merely happen because the id was gone"
        );
    }

    /// Reproduces the race `spawn_and_register_pane_in_directory`'s "tree
    /// before panes" locking now closes: a concurrent structural removal
    /// (here, standing in for any of `handle_close_pane`,
    /// `handle_revert_last_restructure`, or `restore_snapshot`) can remove
    /// `pane_id` from the tree while this function's own pty spawn is
    /// still in flight, i.e. before its resource is inserted into
    /// `state.panes`. Simulates "the removal already happened" by removing
    /// the node from `state.tree` before calling
    /// `spawn_and_register_pane_in_directory`, then asserts the call
    /// notices, tears its own freshly-spawned resource back down, and
    /// returns `NodeRemoved` -- rather than leaking a live pty (child
    /// process, reader thread, forwarder task) keyed by a node id no
    /// longer reachable from any tree, which no later sweep could ever
    /// find again.
    #[tokio::test]
    async fn spawn_and_register_pane_tears_down_its_own_resource_if_the_node_was_removed_first() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let (sound_requests, _playback_task) = crate::sounds::spawn(
            Arc::new(NoopSoundPlayer),
            crate::execution::test_general_client(),
        );
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "new-pane-race-test".to_string(),
            session_cwd: ilium_platform::paths::canonicalize(dir.path())
                .expect("canonical test launch directory"),
            home_dir: dir.path().to_path_buf(),
            snapshot_path: dir.path().join("new-pane-race-test.snapshot.json"),
            socket_path: dir.path().join("new-pane-race-test.sock"),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
            sound_requests,
            custom_signatures: Vec::new(),
            agent_debug_menu_enabled: false,
            progress_monitor_enabled: true,
        }));
        // Repository admission uses the finite execution bank before the
        // node-generation fence, as it does for every production spawn.
        assert!(state
            .execution
            .set(crate::execution::ServerExecution::start().expect("finite server bank"))
            .is_ok());

        let pane_id = {
            let mut tree = state.tree.write().await;
            let group = tree
                .add_group(ROOT_ID, "about-to-be-closed")
                .expect("add the pane's parent group");
            tree.add_pane(group, "cat", PaneContentKind::Terminal)
                .expect("add the pane's tree node")
        };

        // Stand in for a second connection's `ClosePane` (or
        // `RevertLastRestructure`, or a session-recovery restore) landing
        // while this pane's spawn is still in flight: the node is already
        // gone from the tree by the time
        // `spawn_and_register_pane_in_directory`'s own presence check runs.
        state
            .tree
            .write()
            .await
            .remove_node(pane_id)
            .expect("remove the pane's node, simulating a concurrent close");

        let cwd = state.session_cwd.clone();
        let result = crate::ipc::handlers::spawn_and_register_pane_in_directory(
            &state,
            pane_id,
            PaneSnapshotKind::Terminal(TerminalOrigin::Command(long_running_pane_command())),
            &cwd,
        )
        .await;

        assert!(
            matches!(
                result,
                Err(crate::ipc::handlers::RegisterPaneError::NodeRemoved(id)) if id == pane_id
            ),
            "expected NodeRemoved for a node the tree no longer has, got {result:?}"
        );
        assert!(
            !state.panes.read().await.contains_key(&pane_id),
            "a resource must never be registered under a node id absent from the tree -- that \
             is the leak this test guards against"
        );
    }

    #[tokio::test]
    async fn restart_request_flushes_a_recoverable_snapshot_before_the_server_exits() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket_path = directory.path().join("restart-test.sock");
        let snapshot_path = directory.path().join("restart-test.snapshot.json");
        let options = ServerOptions {
            resource_catalog_path: None,
            polling_paths: None,
            session_name: "restart-test".to_string(),
            socket_path: socket_path.clone(),
            snapshot_path: snapshot_path.clone(),
            ready_log_metadata: None,
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            detection_config: DetectionConfig::default(),
            notifications_config: crate::config::NotificationsConfig::default(),
            sound_settings: ilium_sound::SoundSettings::default(),
            sound_config_path: None,
            sound_player: Arc::new(NoopSoundPlayer),
            custom_signatures: Vec::new(),
            session_recovery: SessionRecoveryConfig::RestoreAutomatically,
            agent_debug_menu_enabled: false,
            http_api: HttpApiConfig { port: 0 },
            progress_monitor_enabled: true,
            session_backups_enabled: false,
        };
        let server_task = tokio::spawn(async move {
            let result = run(options).await;
            if let Err(error) = &result {
                eprintln!("ilium-server run() exited with an error: {error}");
            }
            result
        });

        assert!(
            wait_until(
                || SessionEndpoint::from_path(&socket_path).probe_liveness() == Liveness::Live,
                Duration::from_secs(5)
            )
            .await,
            "server did not bind its socket"
        );

        let mut client = SessionEndpoint::from_path(&socket_path)
            .connect()
            .await
            .expect("connect to the session socket");
        write_frame(&mut client, &ClientRequest::RestartServer)
            .await
            .expect("request a snapshot-preserving restart");

        let result = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server did not exit after RestartServer")
            .expect("server task panicked");
        assert!(
            result.is_ok(),
            "server restart should exit cleanly: {result:?}"
        );
        assert!(
            persistence::load_snapshot(&snapshot_path)
                .await
                .expect("read snapshot")
                .is_some(),
            "RestartServer must leave a snapshot for the replacement server"
        );
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;

    fn server_options(
        directory: &tempfile::TempDir,
        socket_path: PathBuf,
        ready_log_metadata: Option<ReadyLogMetadata>,
    ) -> ServerOptions {
        ServerOptions {
            resource_catalog_path: None,
            polling_paths: None,
            session_name: "ready-metadata-test".to_string(),
            socket_path,
            snapshot_path: directory.path().join("session.snapshot.json"),
            ready_log_metadata,
            session_cwd: ilium_platform::paths::canonicalize(directory.path())
                .expect("canonical test launch directory"),
            home_dir: directory.path().to_path_buf(),
            detection_config: DetectionConfig::default(),
            notifications_config: NotificationsConfig::default(),
            sound_settings: ilium_sound::SoundSettings::default(),
            sound_config_path: None,
            sound_player: Arc::new(NoopSoundPlayer),
            custom_signatures: Vec::new(),
            session_recovery: SessionRecoveryConfig::StartFresh,
            agent_debug_menu_enabled: false,
            http_api: HttpApiConfig { port: 0 },
            progress_monitor_enabled: true,
            session_backups_enabled: false,
        }
    }

    #[tokio::test]
    async fn snapshot_admission_refusal_stops_startup_without_replacing_recovery_data() {
        let directory = tempfile::tempdir().expect("directory");
        let mut options = server_options(&directory, directory.path().join("admission.sock"), None);
        options.session_recovery = SessionRecoveryConfig::RestoreAutomatically;
        let path = options.snapshot_path.clone();
        std::fs::write(&path, b"retained recovery source").expect("fixture");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("fixture")
            .set_len(persistence::MAX_ENCODED_SNAPSHOT_BYTES + 1)
            .expect("encoded refusal fixture");
        let original = std::fs::read(&path).expect("original bytes");
        let result = tokio::time::timeout(Duration::from_secs(5), run(options))
            .await
            .expect("refused startup must terminate");
        assert!(matches!(
            result,
            Err(ServerError::Snapshot {
                source: crate::error::SnapshotError::ResourceAdmission(_),
                ..
            })
        ));
        assert_eq!(
            std::fs::read(&path).expect("authoritative readback"),
            original
        );
    }

    /// Asserts through `run` rather than a private helper, because refusing to
    /// displace a live session is the behaviour that matters: two servers must
    /// never both own one project's session.
    #[tokio::test]
    async fn refuses_to_replace_a_live_session_endpoint() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket_path = directory.path().join("live.sock");
        let endpoint = SessionEndpoint::from_path(&socket_path);
        let _listener = endpoint.bind().await.expect("bind an occupying listener");

        let result = run(server_options(&directory, socket_path.clone(), None)).await;

        assert!(
            matches!(&result, Err(ServerError::SessionAlreadyRunning(path)) if *path == socket_path),
            "expected SessionAlreadyRunning, got {result:?}"
        );
        assert_eq!(
            endpoint.probe_liveness(),
            Liveness::Live,
            "the occupying listener must remain usable"
        );
    }

    #[tokio::test]
    async fn ready_metadata_is_published_only_after_the_listener_binds() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket_path = directory.path().join("ready.sock");
        let active_log_path_file = directory.path().join(".active-log-path");
        let log_path = directory.path().join("log-ready.txt");
        let options = server_options(
            &directory,
            socket_path.clone(),
            Some(ReadyLogMetadata {
                active_log_path_file: active_log_path_file.clone(),
                log_path: log_path.clone(),
            }),
        );
        let server_task = tokio::spawn(async move {
            let result = run(options).await;
            if let Err(error) = &result {
                eprintln!("ilium-server run() exited with an error: {error}");
            }
            result
        });

        let published = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if SessionEndpoint::from_path(&socket_path).probe_liveness() == Liveness::Live
                    && active_log_path_file.exists()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(published.is_ok(), "server did not publish ready metadata");

        let contents = std::fs::read_to_string(&active_log_path_file)
            .expect("read atomically published ready metadata");
        assert_eq!(
            contents,
            format!(
                "pid={}\nlog_path={}\n",
                std::process::id(),
                log_path.display()
            )
        );

        let mut client = SessionEndpoint::from_path(&socket_path)
            .connect()
            .await
            .expect("connect to ready server");
        ilium_ipc::write_frame(&mut client, &ilium_ipc::ClientRequest::KillSession)
            .await
            .expect("stop ready server");
        let result = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server did not stop")
            .expect("server task panicked");
        assert!(result.is_ok(), "server stopped with an error: {result:?}");
    }

    #[tokio::test]
    async fn failed_bind_preserves_previous_ready_metadata() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket_path = directory.path().join("already-live.sock");
        let _listener = SessionEndpoint::from_path(&socket_path)
            .bind()
            .await
            .expect("bind live listener");
        let active_log_path_file = directory.path().join(".active-log-path");
        let previous_contents = "pid=42\nlog_path=/tmp/previous-log.txt\n";
        std::fs::write(&active_log_path_file, previous_contents).expect("seed previous metadata");

        let result = run(server_options(
            &directory,
            socket_path,
            Some(ReadyLogMetadata {
                active_log_path_file: active_log_path_file.clone(),
                log_path: directory.path().join("new-log.txt"),
            }),
        ))
        .await;

        assert!(matches!(result, Err(ServerError::SessionAlreadyRunning(_))));
        assert_eq!(
            std::fs::read_to_string(&active_log_path_file).expect("read preserved metadata"),
            previous_contents
        );
    }
}
