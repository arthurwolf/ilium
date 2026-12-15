//! `ServerState`: the single source of truth one running `ilium-server`
//! process owns for the one session it serves (see `CLAUDE.md`: one UDS
//! socket, and therefore one server process, per session -- this is not a
//! multi-session registry).
//!
//! Lock ordering (must be followed everywhere in this crate to avoid
//! deadlock): **`tree` before `panes`**. Both are `tokio::sync::RwLock` so
//! neither can be held across an unrelated `.await` safely assumed away --
//! every call site that needs both takes `tree` first, does its
//! `panes`-locked work, and drops both before returning.

#[allow(dead_code)] // The next connection-writer slice consumes the cursor API.
#[path = "event_journal.rs"]
mod event_journal;
pub(crate) use event_journal::EventSubscription as OrderedEventSubscription;
#[cfg(test)]
pub(crate) const MAXIMUM_ORDERED_EVENT_ENTRIES: usize = event_journal::DEFAULT_MAXIMUM_ENTRIES;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use ilium_core::{NodeId, PaneWorkspace, Tree};
use ilium_detect::AgentSignature;
use ilium_ipc::{ServerEvent, WorkspaceGitStatus};
use tokio::sync::{broadcast, mpsc, watch, Mutex, Notify, RwLock};
use tokio::task::JoinHandle;

use crate::agent_debug::AgentDebugRecorder;
use crate::config::{DetectionConfig, NotificationsConfig};
use crate::pane::PaneResource;
use crate::recovery::RecoveryOwner;
use crate::snapshot_state::SnapshotState;
use crate::sounds::PlaybackSender;

/// Capacity of the per-session broadcast channel. Sized generously for
/// terminal output bursts (a `cat` of a large file can emit many
/// `ScreenUpdate` chunks in a tight loop); a client that falls behind by
/// more than this gets `RecvError::Lagged` rather than blocking every
/// other client or unboundedly growing memory -- see
/// `ilium_pty::PtySession`'s own broadcast channel for the identical
/// tradeoff at the pty layer.
const EVENT_CHANNEL_CAPACITY: usize = 1024;
pub(crate) const MONITORING_COALESCE_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(5);

/// The broadcast ring stores one immutable event allocation and gives each
/// production writer a shared handle. Owned receivers are only used by unit
/// tests that inspect events as values.
pub struct ServerEvents {
    sender: broadcast::Sender<Arc<ServerEvent>>,
    journal: std::sync::OnceLock<event_journal::EventJournal>,
    pub(crate) monitoring: std::sync::Mutex<crate::monitoring_event_log::MonitoringEventLog>,
    pub(crate) monitoring_consumers: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    pub(crate) monitoring_digest_consumers:
        std::sync::Mutex<ilium_control::digest_consumers::DigestConsumers>,
    monitoring_changed: tokio::sync::watch::Sender<u64>,
    pub(crate) resource_monitoring_order: std::sync::Mutex<()>,
    /// Drops detector evidence that only refreshes its timestamp.
    evidence_refresh: std::sync::Mutex<crate::ipc::EvidenceRefreshGate>,
}

/// Wait once for a change, then collect the rest of its burst without polling.
pub(crate) async fn wait_for_monitoring_change(
    changes: &mut tokio::sync::watch::Receiver<u64>,
    window: std::time::Duration,
) -> Result<u64, tokio::sync::watch::error::RecvError> {
    changes.changed().await?;
    tokio::time::sleep(window).await;
    let cursor = *changes.borrow_and_update();
    Ok(cursor)
}

impl ServerEvents {
    pub(crate) fn new() -> Self {
        let (sender, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (monitoring_changed, _) = tokio::sync::watch::channel(0);
        Self {
            sender,
            journal: std::sync::OnceLock::new(),
            monitoring_changed,
            monitoring_consumers: std::sync::Mutex::new(std::collections::HashMap::new()),
            monitoring_digest_consumers: std::sync::Mutex::new(
                ilium_control::digest_consumers::DigestConsumers::default(),
            ),
            resource_monitoring_order: std::sync::Mutex::new(()),
            evidence_refresh: std::sync::Mutex::new(crate::ipc::EvidenceRefreshGate::default()),
            // The fixed nonzero limit bounds retained monitoring records per session.
            monitoring: std::sync::Mutex::new(
                crate::monitoring_event_log::MonitoringEventLog::new(
                    std::num::NonZeroUsize::new(4096).expect("fixed capacity is nonzero"),
                ),
            ),
        }
    }

    pub(crate) fn initialize_journal(&self, quota: ilium_execution::QuotaGroup) -> bool {
        self.journal
            .set(event_journal::EventJournal::new(
                quota,
                event_journal::DEFAULT_MAXIMUM_ENTRIES,
                event_journal::DEFAULT_MAXIMUM_BYTES,
            ))
            .is_ok()
    }

    /// Reserve ordered journal capacity before constructing or committing a
    /// session event. Callers retain their original state until `commit`
    /// succeeds; this path intentionally does not also publish to broadcast.
    pub(crate) fn reserve_ordered(
        &self,
        payload_bytes: usize,
    ) -> Result<event_journal::EventReservation, event_journal::JournalRefusal> {
        self.journal
            .get()
            .ok_or(event_journal::JournalRefusal::NotInitialized)?
            .reserve(payload_bytes)
    }

    #[cfg(test)]
    pub(crate) fn try_publish_ordered(
        &self,
        event: ServerEvent,
        payload_bytes: usize,
    ) -> Result<u64, event_journal::PublishFailure> {
        match self.journal.get() {
            Some(journal) => journal.try_publish(event, payload_bytes),
            None => Err(event_journal::PublishFailure {
                event: Box::new(event),
                refusal: event_journal::JournalRefusal::NotInitialized,
            }),
        }
    }

    pub(crate) fn subscribe_ordered(
        &self,
    ) -> Result<event_journal::EventSubscription, event_journal::JournalRefusal> {
        self.journal
            .get()
            .ok_or(event_journal::JournalRefusal::NotInitialized)?
            .subscribe()
    }

    fn close_ordered(&self) {
        if let Some(journal) = self.journal.get() {
            journal.close();
        }
    }

    pub(crate) fn publish(&self, event: ServerEvent) {
        if matches!(
            event,
            ServerEvent::TreeSnapshot(_)
                | ServerEvent::PaneStatusChanged { .. }
                | ServerEvent::PaneDetectedStateChanged { .. }
                | ServerEvent::PaneProgressChanged { .. }
                | ServerEvent::ResourceWaitChanged { .. }
        ) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            let mut monitoring = self
                .monitoring
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let before = monitoring.latest_cursor();
            if let Err(error) = monitoring.record_server_event(&event, now) {
                tracing::error!(?error, "monitoring event publication failed");
            }
            if monitoring.latest_cursor() != before {
                self.monitoring_changed
                    .send_replace(monitoring.latest_cursor());
            }
        }
        if matches!(
            event,
            ServerEvent::PaneDetectionEvidenceChanged { .. }
                | ServerEvent::PaneDetectedStateChanged { .. }
                | ServerEvent::PaneStateSnapshot { .. }
                | ServerEvent::TreeSnapshot(_)
        ) {
            // Decide and send under one lock so the gate's record of what
            // clients saw follows the channel order.
            let mut gate = self
                .evidence_refresh
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if gate.admit(&event) {
                let _ = self.sender.send(Arc::new(event));
            }
            return;
        }
        let _ = self.sender.send(Arc::new(event));
    }

    pub(crate) fn record_monitoring(
        &self,
        pane_id: Option<NodeId>,
        kind: ilium_ipc::MonitoringEventKind,
        summary: &str,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let mut monitoring = self
            .monitoring
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match monitoring.append(pane_id, kind, now, summary) {
            Ok(cursor) => {
                self.monitoring_changed.send_replace(cursor);
            }
            Err(error) => tracing::error!(?error, "monitoring event publication failed"),
        }
    }

    pub(crate) fn subscribe_monitoring(&self) -> tokio::sync::watch::Receiver<u64> {
        self.monitoring_changed.subscribe()
    }

    pub(crate) fn sync_monitoring_tree(&self, tree: &ilium_core::Tree) {
        self.monitoring
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace_tree_context(tree);
    }

    pub(crate) fn record_resource_revision(&self, revision: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let mut monitoring = self
            .monitoring
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let before = monitoring.latest_cursor();
        if let Err(error) = monitoring.record_resource_revision(revision, now) {
            tracing::error!(?error, "resource monitoring publication failed");
        }
        if monitoring.latest_cursor() != before {
            self.monitoring_changed
                .send_replace(monitoring.latest_cursor());
        }
    }

    pub(crate) fn subscribe_shared(&self) -> broadcast::Receiver<Arc<ServerEvent>> {
        self.sender.subscribe()
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.sender.receiver_count() > 0
    }

    #[cfg(test)]
    pub(crate) fn subscribe_owned(&self) -> OwnedServerEventReceiver {
        OwnedServerEventReceiver {
            receiver: self.sender.subscribe(),
        }
    }
}

#[cfg(test)]
pub(crate) struct OwnedServerEventReceiver {
    receiver: broadcast::Receiver<Arc<ServerEvent>>,
}

#[cfg(test)]
impl OwnedServerEventReceiver {
    pub(crate) async fn recv(&mut self) -> Result<ServerEvent, broadcast::error::RecvError> {
        self.receiver.recv().await.map(|event| (*event).clone())
    }

    pub(crate) fn try_recv(&mut self) -> Result<ServerEvent, broadcast::error::TryRecvError> {
        self.receiver.try_recv().map(|event| (*event).clone())
    }
}

pub type PaneRegistry = HashMap<NodeId, PaneResource>;

pub(crate) const MAXIMUM_CACHED_PROGRESS_SET_REQUESTS: usize = 512;
pub(crate) type ProgressSetResult =
    Result<ilium_ipc::ProgressMonitorAccepted, ilium_ipc::ProgressMonitorRejection>;

/// Worktree creation, pruning, removal, and automatic close requests outlive
/// their IPC connections once Git may have changed the repository. Shutdown
/// stops accepting requests, then joins every task before the server exits.
pub(crate) const MAXIMUM_WORKSPACE_MUTATION_TASKS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceTaskRejection {
    ShuttingDown,
    AtCapacity,
}

#[derive(Default)]
struct WorkspaceCreationTasks {
    closed: bool,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProgressSetRequestIdentity {
    pub pane_id: NodeId,
    pub command: String,
    pub interval_seconds: u32,
}

#[derive(Debug, Clone)]
// Cold path, one value per progress registration: boxing would only add
// indirection at every match site.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ProgressSetRequestOutcome {
    Pending(tokio::sync::watch::Sender<Option<ProgressSetResult>>),
    Complete(ProgressSetResult),
}

#[derive(Debug, Clone)]
pub(crate) struct ProgressSetRequestRecord {
    pub identity: ProgressSetRequestIdentity,
    pub outcome: ProgressSetRequestOutcome,
}

#[derive(Default)]
pub(crate) struct ProgressSetRequestCache {
    pub records: HashMap<u64, ProgressSetRequestRecord>,
    pub completed_order: VecDeque<u64>,
}

/// One accepted rule set and its execution generation. A queued delivery
/// belongs to the generation that matched it, even if settings later cycle
/// back to identical values.
#[derive(Default)]
pub struct VersionedTextTriggerSettings {
    pub settings: ilium_ipc::TextTriggerSettings,
    pub revision: u64,
    // The original accepted allocation stays charged until replacement/drop.
    pub(crate) retention: Option<std::sync::Arc<ilium_execution::StorageAdmission>>,
}

/// One coherent runtime snapshot consumed by the detector. Keeping the
/// interval and registry update under one lock ensures a detection tick never
/// combines values from two Settings revisions.
pub struct AgentDetectionRuntimeSettings {
    pub detection: DetectionConfig,
    pub custom_signatures: Vec<AgentSignature>,
    pub revision: u64,
}

#[derive(Default)]
struct TerminalSubscriptionCounts {
    all_panes: usize,
    panes: HashMap<NodeId, usize>,
}

/// Construction-time values for one project-session server. Keeping this as
/// one explicit contract prevents positional path/config arguments from being
/// swapped as the state gains another project-scoped dependency.
pub struct ServerStateOptions {
    pub session_name: String,
    pub session_cwd: PathBuf,
    pub home_dir: PathBuf,
    pub snapshot_path: PathBuf,
    /// This session's Unix domain socket path. Injected as
    /// `ILIUM_SESSION_SOCKET` into every spawned terminal pane's environment
    /// (see `crate::pane::spawn_terminal_session`) so a process running
    /// inside a pane -- e.g. the `ilium progress set` CLI subcommand -- can
    /// address this exact server without the caller needing to already know
    /// the session's runtime-directory layout.
    pub socket_path: PathBuf,
    pub detection_config: DetectionConfig,
    pub notifications_config: NotificationsConfig,
    pub(crate) sound_settings: Arc<crate::sounds::SharedSoundSettings>,
    pub(crate) sound_requests: PlaybackSender,
    pub custom_signatures: Vec<AgentSignature>,
    pub agent_debug_menu_enabled: bool,
    pub progress_monitor_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceClosePreference {
    pub pane_id: NodeId,
    pub workspace_id: Option<String>,
    pub worktree_root: PathBuf,
    pub policy: ilium_ipc::WorkspaceClosePolicy,
}

impl WorkspaceClosePreference {
    pub(crate) fn matches_workspace(&self, workspace: &ilium_core::PaneWorkspace) -> bool {
        self.workspace_id == workspace.workspace_id && self.worktree_root == workspace.worktree_root
    }
}

pub struct ServerState {
    pub blocking_errors: std::sync::Mutex<Vec<ilium_ipc::BlockingError>>,
    blocking_error_generations:
        std::sync::Mutex<std::collections::HashMap<(Option<NodeId>, String), u64>>,
    blocking_error_next_generation: std::sync::atomic::AtomicU64,
    pub(crate) resources: std::sync::OnceLock<crate::resources::ResourceService>,
    pub(crate) polling: crate::polling_detection::PollingService,
    pub session_name: String,
    /// Canonical project boundary shared by every pane in this server.
    pub session_cwd: PathBuf,
    /// Home containing the local built-in provider transcript stores.
    pub home_dir: PathBuf,
    pub snapshot_path: PathBuf,
    pub socket_path: PathBuf,
    pub agent_detection_settings: tokio::sync::RwLock<AgentDetectionRuntimeSettings>,
    pub agent_detection_settings_transaction: Mutex<()>,
    /// Live `[notifications]` settings; the config watcher refreshes them.
    pub notifications_config: RwLock<NotificationsConfig>,
    /// Live cache policy; subscribers are notified when the shared file changes.
    pub(crate) cache_keepalive: watch::Sender<ilium_core::cache_keepalive::CacheKeepaliveSettings>,
    /// Bounds repeated task-outcome alerts per pane. Held only briefly and
    /// never across an await.
    pub task_outcome_coalescer: std::sync::Mutex<crate::notifications::TaskOutcomeCoalescer>,
    pub(crate) sound_settings: RwLock<Arc<crate::sounds::SharedSoundSettings>>,
    /// Last server-accepted Text Trigger configuration. Execution state is
    /// added separately so a rejected candidate never replaces this value.
    pub text_trigger_settings: RwLock<VersionedTextTriggerSettings>,
    /// Set before restored panes or IPC consumers can execute.
    pub(crate) text_trigger_config_path: std::sync::OnceLock<PathBuf>,
    /// Serializes source read, validation, mutation, and publication.
    /// Acquire before text_trigger_settings; never while holding tree/panes.
    pub(crate) text_trigger_settings_transaction: Mutex<()>,
    pub(crate) sound_requests: PlaybackSender,
    pub tree: std::sync::Arc<RwLock<Tree>>,
    pub panes: std::sync::Arc<RwLock<PaneRegistry>>,
    /// Monotonic activity observations, including unsubscribed terminal output.
    pub(crate) recent_activity: std::sync::Mutex<crate::recent_activity::RecentActivity>,
    /// Server-owned, pane-keyed semantic debug history. It is separate from
    /// the hot tree snapshot transported after structural changes.
    pub agent_debug: std::sync::Arc<AgentDebugRecorder>,
    /// Most recently selected terminal launch directory in this session.
    pub last_terminal_working_directory: Mutex<Option<PathBuf>>,
    /// Single accepted snapshot-resolution task and its original retry slot.
    pub(crate) recovery: RecoveryOwner,
    /// One pre-restructure snapshot per project. A project-scoped revert
    /// restores only that project's subtree, leaving concurrent work in
    /// every other project intact.
    /// Apply and undo share one publication boundary; socket replies occur after release.
    pub restructure_transaction: Mutex<()>,
    pub restructure_undo: Mutex<HashMap<NodeId, Tree>>,
    pub restructure_title_revisions:
        Mutex<HashMap<NodeId, Vec<ilium_core::NodePresentationRevision>>>,
    pub snapshot_write_lock: std::sync::Arc<Mutex<()>>,
    pub(crate) snapshot_io: tokio::sync::OnceCell<crate::snapshot_io::SnapshotIo>,
    /// Finite CPU/I/O bank, started once before interactive coordination.
    pub(crate) execution: std::sync::OnceLock<crate::execution::ServerExecution>,
    pub(crate) control_tokens: std::sync::OnceLock<ilium_control::access::Tokens>,
    pub(crate) control_audit_lock: std::sync::Arc<Mutex<()>>,
    pub(crate) monitoring_signal_refresh: Mutex<usize>,
    /// Native publication owns its path and generations; no process-global path.
    pub(crate) startup_progress: std::sync::OnceLock<Arc<crate::startup_progress::Publisher>>,
    /// Keep applied logging transitions and their IPC broadcasts in one order.
    pub(crate) debug_logging_transaction: Mutex<()>,
    /// Serializes schedule replacement with the executor's final freshness
    /// check and PTY write. Lock ordering is this mutex, then `tree`, then
    /// `panes`; no other workflow acquires it, so a replaced timer cannot fire
    /// after its replacement was accepted.
    pub scheduled_input_transaction: Mutex<()>,
    /// Serializes enqueue/clear mutations with completion-driven delivery so
    /// a successful PTY write advances exactly the FIFO head it observed.
    pub prompt_queue_transaction: Mutex<()>,
    /// Finite menu-query admission, including discovery before a repository is known.
    pub(crate) repo_facts_admission: tokio::sync::Semaphore,
    pub(crate) repo_discovery_cache: crate::repo_facts_cache::FactsCache<ilium_git::Repository>,
    pub(crate) repo_facts_cache: crate::repo_facts_cache::FactsCache<ilium_ipc::RepoFacts>,
    /// Serializes workspace creation and removal within this server for a
    /// canonical Git common directory. Cooperating servers also take the
    /// platform repository lease before the spawn lock; external Git does not.
    /// Acquire this before tree/pane locks and never hold those locks across
    /// a Git command.
    pub(crate) workspace_repository_locks: Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<()>>>>,
    /// One contender at a time acquires the native spawn's combined credits
    /// and workspace fence. Never held while the spawn job executes.
    pub(crate) native_spawn_admission_lock: Mutex<()>,
    /// Serializes the shared PTY spawn path with workspace removal in this
    /// server. Cooperating processes additionally take the repository lease.
    /// This mutex does not exclude arbitrary external file access or tree edits.
    /// Acquire after a workspace repository lock, before tree/pane locks.
    pub(crate) workspace_spawn_lock: Arc<Mutex<()>>,
    /// Pane IDs currently undergoing replacement. The standard mutex is held
    /// only for set membership changes, never across an await.
    pub(crate) replacing_panes: std::sync::Mutex<HashSet<NodeId>>,
    /// Runtime-only Git facts. The tree stores creation provenance, never
    /// potentially stale dirty counts or upstream information.
    pub(crate) workspace_git_status_cache: RwLock<HashMap<NodeId, WorkspaceGitStatus>>,
    pub(crate) workspace_close_preferences:
        std::sync::Arc<RwLock<HashMap<NodeId, WorkspaceClosePreference>>>,
    /// Recaps clients produced, fenced by session and generation. Persisted
    /// in the session snapshot; the server never generates them.
    pub(crate) recaps: std::sync::Arc<RwLock<HashMap<NodeId, crate::persistence::PersistedRecap>>>,
    workspace_git_full_requests: mpsc::Sender<NodeId>,
    workspace_git_full_receiver: Mutex<Option<mpsc::Receiver<NodeId>>>,
    workspace_creation_tasks: std::sync::Mutex<WorkspaceCreationTasks>,
    /// Whether the on-disk crash-recovery snapshot still matches
    /// `tree`/`panes`, and whether this session wants one at all. Request
    /// Ordinary request handlers (`crate::ipc::handlers`) mark it through
    /// [`ServerState::request_snapshot_save`] instead of writing to disk
    /// inline on the request path (see
    /// `crate::persistence::spawn_snapshot_writer`). Explicit durability
    /// barriers serialize on `snapshot_write_lock` independently of this
    /// best-effort dirty flag.
    ///
    /// Private, and reached only through the methods below: its two
    /// interesting transitions -- "a mutation needs persisting" and "this
    /// session was killed and must never be persisted again" -- are a single
    /// atomic state machine precisely so no call site can sequence them by
    /// hand. See [`crate::snapshot_state`] for why that is not optional.
    snapshot_state: SnapshotState,
    /// Wakes `crate::persistence::spawn_snapshot_writer`'s background
    /// task. `Notify` only ever stores a single outstanding permit, which
    /// is exactly the coalescing behavior wanted here: any number of
    /// `request_snapshot_save` calls that land faster than the writer's
    /// debounce window collapse into one wakeup.
    pub snapshot_requested: Notify,
    snapshot_writer_stopping: std::sync::atomic::AtomicBool,
    snapshot_writer_failed: std::sync::atomic::AtomicBool,
    snapshot_writer_stop_requested: Notify,
    /// Wakes the single scheduled-input executor whenever the nearest
    /// deadline may have changed (new schedule, replacement, or pane close).
    /// One coalesced permit is sufficient because the executor always scans
    /// the authoritative tree again before deciding what to wait for.
    pub scheduled_input_changed: Notify,
    /// Wakes the deadline-driven detection loop when a new pane or a user
    /// interaction pulls a pane's next check earlier than its current sleep.
    pub detection_schedule_changed: Notify,
    /// Broadcast to attached clients through shared immutable event handles.
    /// Production connections use `subscribe_shared`; tests can request an
    /// owned value receiver when they need to inspect event contents.
    pub events: ServerEvents,
    /// Aggregate of connection-local right-panel subscriptions. PTY
    /// forwarders consult this before building and broadcasting a raw-output
    /// frame; the PTY journal remains authoritative when no client displays a
    /// pane. A synchronous mutex is appropriate because updates are tiny,
    /// infrequent focus transitions and the read check never awaits.
    terminal_subscription_counts: std::sync::Mutex<TerminalSubscriptionCounts>,
    /// Monotonic invalidation token for PTY forwarders' connection-demand
    /// caches. Output is orders of magnitude more frequent than focus or
    /// attachment changes, so forwarders pay one relaxed-sized atomic load
    /// per chunk and consult `terminal_subscription_counts` only after this
    /// revision changes.
    terminal_subscription_revision: std::sync::atomic::AtomicU64,
    /// Signaled by the `KillSession` handler; `run`'s top-level select
    /// loop treats this as "stop accepting connections and exit."
    pub shutdown: Notify,
    /// Every spawned per-connection task's handle, so a `KillSession`
    /// shutdown can abort connections that are blocked reading with no
    /// request coming (an idle attached client) instead of leaking them.
    /// Pruned of already-finished handles on each insert rather than
    /// letting it grow unboundedly across a long-lived session with many
    /// short-lived connections.
    pub connection_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// Live policy for whether `SetPaneProgressMonitor` is accepted at all --
    /// see `ClientRequest::UpdateProgressMonitorEnabled`. A plain
    /// `AtomicBool` (rather than going through `tree`/`panes`) because this
    /// is a session-wide switch with no per-pane state of its own, checked
    /// on every `SetPaneProgressMonitor` and updated only by its own
    /// handler.
    progress_monitor_enabled: std::sync::atomic::AtomicBool,
    /// Live setting observed by the owned rolling-backup task. A watch
    /// channel lets disabling stop future captures promptly without adding
    /// a versioned IPC request that older servers could not understand.
    session_backups_enabled: watch::Sender<bool>,
    /// Allocates process-local monitor generations. Zero is reserved for
    /// "no monitor"; persisted registrations receive a fresh generation
    /// when restored so stale clients can never clear their successor.
    next_progress_monitor_id: std::sync::atomic::AtomicU64,
    /// Bounded session-scoped replay cache for `SetPaneProgressMonitor`.
    /// Request IDs remain meaningful across a CLI reconnect to this server;
    /// argument collisions are rejected instead of replacing a monitor twice.
    pub(crate) progress_set_requests: Mutex<ProgressSetRequestCache>,
    /// Broker between `ilium voice say` connections and the interactive
    /// client that hosts the voice session (see `crate::voice_relay`).
    pub(crate) voice_text: crate::voice_relay::VoiceTextRelay,
    /// The single task retrying saved panes that failed to start (see
    /// `crate::unrestored`). Replaced on each restore, aborted on shutdown.
    unrestored_retry_task: std::sync::Mutex<Option<crate::task_guard::AbortOnDropHandle<()>>>,
    /// Always-on, size-capped server lifecycle log (see `crate::lifecycle_log`).
    pub(crate) lifecycle_log: std::sync::OnceLock<crate::lifecycle_log::LifecycleLog>,
    // Declared last so restored data fields drop before this final state lease.
    restored_snapshot_storage: std::sync::Mutex<Option<Arc<ilium_execution::StorageAdmission>>>,
}

impl ServerState {
    pub(crate) fn snapshot_read_storage(&self) -> Option<Arc<ilium_execution::StorageAdmission>> {
        self.restored_snapshot_storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    pub(crate) fn retain_snapshot_read_storage(
        &self,
        storage: Arc<ilium_execution::StorageAdmission>,
    ) {
        *self
            .restored_snapshot_storage
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(storage);
    }

    pub(crate) async fn workspace_repository_lock(
        &self,
        common_dir: &std::path::Path,
    ) -> std::sync::Arc<Mutex<()>> {
        let mut locks = self.workspace_repository_locks.lock().await;
        locks
            .entry(common_dir.to_path_buf())
            .or_insert_with(|| std::sync::Arc::new(Mutex::new(())))
            .clone()
    }

    /// Installs the unrestored-pane retry task, aborting any previous one.
    pub(crate) fn set_unrestored_retry_task(&self, handle: JoinHandle<()>) {
        let previous = self
            .unrestored_retry_task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(crate::task_guard::AbortOnDropHandle::new(handle));
        drop(previous);
    }

    /// Aborts the unrestored-pane retry task during shutdown.
    pub(crate) fn stop_unrestored_retry_task(&self) {
        let task = self
            .unrestored_retry_task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(task);
    }

    /// Admit before spawning so rejected mutations never start and consume no task slot.
    pub(crate) fn spawn_workspace_mutation_task<F>(
        &self,
        future: F,
    ) -> Result<(), WorkspaceTaskRejection>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.workspace_creation_tasks.lock().unwrap();
        if tasks.closed {
            return Err(WorkspaceTaskRejection::ShuttingDown);
        }
        tasks.handles.retain(|task| !task.is_finished());
        if tasks.handles.len() >= MAXIMUM_WORKSPACE_MUTATION_TASKS {
            return Err(WorkspaceTaskRejection::AtCapacity);
        }
        let handle = tokio::spawn(future);
        tasks.handles.push(handle);
        Ok(())
    }

    pub(crate) fn accepts_workspace_creation(&self) -> bool {
        !self.workspace_creation_tasks.lock().unwrap().closed
    }

    /// Git commands are bounded by the adapter, and no newly accepted task
    /// can start after this drain begins. Never abort a live Git mutation.
    pub(crate) async fn finish_workspace_creation_tasks(&self) {
        let handles = {
            let mut tasks = self.workspace_creation_tasks.lock().unwrap();
            tasks.closed = true;
            std::mem::take(&mut tasks.handles)
        };
        for handle in handles {
            if let Err(error) = handle.await {
                tracing::error!("workspace mutation task failed during shutdown: {error}");
                // Report both create and prune task failures.
            }
        }
    }

    pub fn new(options: ServerStateOptions) -> Self {
        let events = ServerEvents::new();
        let (workspace_git_full_requests, workspace_git_full_receiver) = mpsc::channel(256);
        let mut tree = Tree::new();
        // A brand-new session always starts with the launch directory as its
        // first top-level project; the server's `session_cwd` remains the
        // host for session-wide socket/log/snapshot state.
        tree.ensure_launch_project(options.session_cwd.clone())
            .expect("a new tree always accepts its launch project");
        Self {
            resources: std::sync::OnceLock::new(),
            polling: crate::polling_detection::PollingService::default(),
            blocking_errors: std::sync::Mutex::new(Vec::new()),
            blocking_error_generations: std::sync::Mutex::new(std::collections::HashMap::new()),
            blocking_error_next_generation: std::sync::atomic::AtomicU64::new(1),
            session_name: options.session_name,
            session_cwd: options.session_cwd,
            home_dir: options.home_dir,
            snapshot_path: options.snapshot_path,
            socket_path: options.socket_path,
            agent_detection_settings: tokio::sync::RwLock::new(AgentDetectionRuntimeSettings {
                detection: options.detection_config,
                custom_signatures: options.custom_signatures,
                revision: 0,
            }),
            agent_detection_settings_transaction: Mutex::new(()),
            notifications_config: RwLock::new(options.notifications_config),
            cache_keepalive: watch::channel(Default::default()).0,
            task_outcome_coalescer: std::sync::Mutex::default(),
            sound_settings: RwLock::new(options.sound_settings),
            text_trigger_settings: RwLock::new(VersionedTextTriggerSettings::default()),
            text_trigger_config_path: std::sync::OnceLock::new(),
            text_trigger_settings_transaction: Mutex::new(()),
            sound_requests: options.sound_requests,
            tree: std::sync::Arc::new(RwLock::new(tree)),
            panes: std::sync::Arc::new(RwLock::new(HashMap::new())),
            recent_activity: std::sync::Mutex::default(),
            agent_debug: std::sync::Arc::new(AgentDebugRecorder::new(
                options.agent_debug_menu_enabled,
            )),
            last_terminal_working_directory: Mutex::new(None),
            recovery: RecoveryOwner::default(),
            restructure_transaction: Mutex::new(()),
            restructure_undo: Mutex::new(HashMap::new()),
            restructure_title_revisions: Mutex::new(HashMap::new()),
            snapshot_write_lock: std::sync::Arc::new(Mutex::new(())),
            snapshot_io: tokio::sync::OnceCell::new(),
            execution: std::sync::OnceLock::new(),
            control_tokens: std::sync::OnceLock::new(),
            control_audit_lock: std::sync::Arc::new(Mutex::new(())),
            monitoring_signal_refresh: Mutex::new(0),
            startup_progress: std::sync::OnceLock::new(),
            debug_logging_transaction: Mutex::new(()),
            scheduled_input_transaction: Mutex::new(()),
            prompt_queue_transaction: Mutex::new(()),
            repo_facts_admission: tokio::sync::Semaphore::new(32),
            repo_discovery_cache: Default::default(),
            repo_facts_cache: Default::default(),
            workspace_repository_locks: Mutex::new(HashMap::new()),
            native_spawn_admission_lock: Mutex::new(()),
            workspace_spawn_lock: Arc::new(Mutex::new(())),
            replacing_panes: std::sync::Mutex::new(HashSet::new()),
            workspace_git_status_cache: RwLock::new(HashMap::new()),
            workspace_close_preferences: std::sync::Arc::new(RwLock::new(HashMap::new())),
            recaps: std::sync::Arc::new(RwLock::new(HashMap::new())),
            workspace_git_full_requests,
            workspace_git_full_receiver: Mutex::new(Some(workspace_git_full_receiver)),
            workspace_creation_tasks: std::sync::Mutex::new(WorkspaceCreationTasks::default()),
            snapshot_state: SnapshotState::new(),
            snapshot_requested: Notify::new(),
            snapshot_writer_stopping: std::sync::atomic::AtomicBool::new(false),
            snapshot_writer_failed: std::sync::atomic::AtomicBool::new(false),
            snapshot_writer_stop_requested: Notify::new(),
            scheduled_input_changed: Notify::new(),
            detection_schedule_changed: Notify::new(),
            events,
            terminal_subscription_counts: std::sync::Mutex::new(
                TerminalSubscriptionCounts::default(),
            ),
            terminal_subscription_revision: std::sync::atomic::AtomicU64::new(0),
            shutdown: Notify::new(),
            connection_tasks: std::sync::Mutex::new(Vec::new()),
            progress_monitor_enabled: std::sync::atomic::AtomicBool::new(
                options.progress_monitor_enabled,
            ),
            session_backups_enabled: watch::channel(true).0,
            next_progress_monitor_id: std::sync::atomic::AtomicU64::new(1),
            progress_set_requests: Mutex::new(ProgressSetRequestCache::default()),
            voice_text: crate::voice_relay::VoiceTextRelay::default(),
            unrestored_retry_task: std::sync::Mutex::new(None),
            lifecycle_log: std::sync::OnceLock::new(),
            restored_snapshot_storage: std::sync::Mutex::new(None),
        }
    }

    pub(crate) async fn take_workspace_git_full_receiver(&self) -> mpsc::Receiver<NodeId> {
        self.workspace_git_full_receiver
            .lock()
            .await
            .take()
            .expect("the Git status coordinator starts once per server")
    }

    /// A bounded request queue keeps repeated pointer movement from starting
    /// unbounded Git work. The periodic coordinator remains authoritative.
    pub(crate) fn queue_full_git_status(&self, pane_id: NodeId) -> bool {
        self.workspace_git_full_requests.try_send(pane_id).is_ok()
    }

    /// Publishes only a changed Git fact for the exact workspace that was
    /// probed. Tree-before-cache locking prevents a late probe from reviving
    /// status for a closed or replaced pane.
    pub(crate) async fn publish_pane_git_status(
        &self,
        pane_id: NodeId,
        workspace: &PaneWorkspace,
        status: WorkspaceGitStatus,
    ) -> bool {
        let tree = self.tree.read().await;
        if tree.pane_workspace(pane_id) != Some(workspace) {
            return false;
        }
        let mut cache = self.workspace_git_status_cache.write().await;
        let has_changed = cache.get(&pane_id).is_none_or(|old| {
            let mut old = old.clone();
            let mut new = status.clone();
            old.checked_at_unix_millis = 0;
            new.checked_at_unix_millis = 0;
            old.full_checked_at_unix_millis = old.full_checked_at_unix_millis.map(|_| 0);
            new.full_checked_at_unix_millis = new.full_checked_at_unix_millis.map(|_| 0);
            old != new
        });
        cache.insert(pane_id, status.clone());
        drop(cache);
        drop(tree);
        if has_changed {
            self.broadcast(ServerEvent::PaneGitStatusChanged { pane_id, status });
        }
        has_changed
    }

    /// Whether `SetPaneProgressMonitor` is currently accepted.
    pub fn is_progress_monitor_enabled(&self) -> bool {
        self.progress_monitor_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Applies a live `UpdateProgressMonitorEnabled` toggle. `Relaxed` is
    /// sufficient: every accepting/rejecting read of this flag
    /// (`handle_set_pane_progress_monitor`) has no other memory it must
    /// stay ordered with, unlike `snapshot_state`'s kill/dirty pair.
    pub fn set_progress_monitor_enabled(&self, enabled: bool) {
        self.progress_monitor_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn session_backups_enabled(&self) -> bool {
        *self.session_backups_enabled.borrow()
    }

    pub fn set_session_backups_enabled(&self, enabled: bool) {
        if self.session_backups_enabled() != enabled {
            self.session_backups_enabled.send_replace(enabled);
        }
    }

    pub fn watch_session_backups_enabled(&self) -> watch::Receiver<bool> {
        self.session_backups_enabled.subscribe()
    }

    pub async fn agent_detection_settings_snapshot(
        &self,
    ) -> (DetectionConfig, Vec<AgentSignature>) {
        let (_, detection, custom_signatures) = self.agent_detection_versioned_snapshot().await;
        (detection, custom_signatures)
    }

    pub async fn agent_detection_versioned_snapshot(
        &self,
    ) -> (u64, DetectionConfig, Vec<AgentSignature>) {
        let settings = self.agent_detection_settings.read().await;
        (
            settings.revision,
            settings.detection,
            settings.custom_signatures.clone(),
        )
    }

    pub async fn replace_agent_detection_settings(
        &self,
        detection: DetectionConfig,
        custom_signatures: Vec<AgentSignature>,
    ) {
        let mut current = self.agent_detection_settings.write().await;
        *current = AgentDetectionRuntimeSettings {
            detection,
            custom_signatures,
            revision: current.revision.saturating_add(1),
        };
    }

    /// Returns a non-zero, monotonically increasing generation used to fence
    /// replacement, terminal delivery, and clear requests for one monitor.
    pub fn allocate_progress_monitor_id(&self) -> u64 {
        self.next_progress_monitor_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Registers a spawned connection task's handle for shutdown-time
    /// cancellation, first dropping any handles for connections that have
    /// already ended on their own.
    pub fn track_connection_task(&self, handle: JoinHandle<()>) {
        // Poisoned-lock panic would mean a prior holder panicked while
        // holding this uncontended, in-memory-only lock -- unrecoverable
        // for the whole server, consistent with how `ilium-pty` treats
        // its own poisoned locks.
        let mut tasks = self.connection_tasks.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    /// Aborts every tracked connection task. Called explicitly, once, on
    /// `run`'s own clean-shutdown path; also invoked automatically by
    /// `Drop` below as a safety net for the abnormal path where this
    /// `ServerState` is torn down without `run` ever reaching that code
    /// (see `crate::task_guard`'s module doc for the matching guard on the
    /// background tasks that otherwise keep this state's `Arc` alive).
    ///
    /// Recovers from a poisoned lock instead of unwrapping it: this is the
    /// body of `Drop::drop` below, which runs on exactly the abnormal
    /// teardown path where some other holder of this lock may have
    /// panicked -- unwrapping here would panic *again* while already
    /// unwinding, which aborts the whole process instead of letting this
    /// safety net do its one job. A `Vec<JoinHandle<()>>` behind a poisoned
    /// lock is never left in a logically invalid state (no invariant spans
    /// more than one `Vec` method call), so recovering the guard and
    /// proceeding to abort every handle is safe.
    pub fn abort_all_connection_tasks(&self) {
        self.events.close_ordered();
        let tasks = self
            .connection_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for task in tasks.iter() {
            task.abort();
        }
    }

    /// Best-effort broadcast: an `Err` here only ever means there are
    /// currently zero attached clients, which is a normal state (no
    /// terminal attached right now), not a failure worth logging.
    pub(crate) fn begin_error_operation(&self, node_id: Option<NodeId>, operation: &str) -> u64 {
        let mut generations = self
            .blocking_error_generations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let generation = self
            .blocking_error_next_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if generations.len() >= 8192 {
            if let Some(key) = generations.keys().next().cloned() {
                generations.remove(&key);
            }
        }
        generations.insert((node_id, operation.to_string()), generation);
        generation
    }

    pub(crate) fn record_current_blocking_error(
        &self,
        node_id: Option<NodeId>,
        operation: &str,
        generation: u64,
        message: &str,
    ) {
        let generations = self
            .blocking_error_generations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if generations.get(&(node_id, operation.to_string())) == Some(&generation) {
            self.record_blocking_error(node_id, operation, message);
        }
    }

    pub(crate) fn clear_current_blocking_error(
        &self,
        node_id: Option<NodeId>,
        operation: &str,
        generation: u64,
    ) {
        let generations = self
            .blocking_error_generations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if generations.get(&(node_id, operation.to_string())) == Some(&generation) {
            self.clear_blocking_error(node_id, operation);
        }
    }

    pub(crate) fn prune_blocking_errors(&self, tree: &Tree) {
        let mut errors = self
            .blocking_errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let previous = errors.len();
        errors.retain(|error| {
            error
                .node_id
                .is_none_or(|node_id| tree.get(node_id).is_some())
        });
        if errors.len() == previous {
            return;
        }
        // Publishing under the short store lock preserves snapshot order:
        // an older failure cannot overtake a newer successful recovery.
        let snapshot = errors.clone();
        self.events
            .publish(ServerEvent::BlockingErrorsSnapshot { errors: snapshot });
    }

    /// Bounded, deduplicated active failures. Retry success clears its own scope.
    pub(crate) fn record_blocking_error(
        &self,
        node_id: Option<NodeId>,
        operation: &str,
        message: &str,
    ) {
        let mut errors = self
            .blocking_errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if errors.iter().any(|error| {
            error.node_id == node_id && error.operation == operation && error.message == message
        }) {
            return;
        }
        // Keep the latest actionable failure per operation, without evicting
        // another node's failure during repeated restore retries.
        errors.retain(|error| error.node_id != node_id || error.operation != operation);
        if errors.len() >= 4095 {
            errors.remove(0);
            if !errors
                .iter()
                .any(|error| error.operation == "error_capacity")
            {
                errors.push(ilium_ipc::BlockingError {
                    node_id: None,
                    operation: "error_capacity".to_string(),
                    message: "Too many unresolved errors; older messages were discarded. Resolve errors and retry affected operations.".to_string(),
                });
            }
        }
        let mut message = message.to_string();
        if message.len() > 8192 {
            let mut end = 8192;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
            message.push_str(" … (message truncated)");
        }
        errors.push(ilium_ipc::BlockingError {
            node_id,
            operation: operation.to_string(),
            message: message.clone(),
        });
        self.events
            .record_monitoring(node_id, ilium_ipc::MonitoringEventKind::Error, &message);
        // Publishing under the short store lock preserves snapshot order:
        // an older failure cannot overtake a newer successful recovery.
        let snapshot = errors.clone();
        self.events
            .publish(ServerEvent::BlockingErrorsSnapshot { errors: snapshot });
    }

    pub(crate) fn clear_blocking_error(&self, node_id: Option<NodeId>, operation: &str) {
        let mut errors = self
            .blocking_errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let previous = errors.len();
        errors.retain(|error| error.node_id != node_id || error.operation != operation);
        if errors.len() == previous {
            return;
        }
        // Publishing under the short store lock preserves snapshot order:
        // an older failure cannot overtake a newer successful recovery.
        let snapshot = errors.clone();
        self.events
            .publish(ServerEvent::BlockingErrorsSnapshot { errors: snapshot });
    }

    pub(crate) fn blocking_errors_snapshot(&self) -> Vec<ilium_ipc::BlockingError> {
        self.blocking_errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn broadcast(&self, event: ServerEvent) {
        if let ServerEvent::Error { message } = &event {
            self.record_blocking_error(None, "session", message);
        }
        self.events.publish(event);
    }

    /// Atomically replaces one connection's contribution to the aggregate
    /// terminal subscription counts.
    pub(crate) fn replace_terminal_subscriptions(
        &self,
        previous_all: bool,
        previous_panes: &std::collections::HashSet<NodeId>,
        next_all: bool,
        next_panes: &std::collections::HashSet<NodeId>,
    ) {
        let mut counts = self.terminal_subscription_counts.lock().unwrap();
        if previous_all {
            counts.all_panes = counts.all_panes.saturating_sub(1);
        }
        for pane_id in previous_panes {
            let should_remove = if let Some(count) = counts.panes.get_mut(pane_id) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
            if should_remove {
                counts.panes.remove(pane_id);
            }
        }
        if next_all {
            counts.all_panes = counts.all_panes.saturating_add(1);
        }
        for pane_id in next_panes {
            counts
                .panes
                .entry(*pane_id)
                .and_modify(|count| *count = count.saturating_add(1))
                .or_insert(1);
        }
        drop(counts);
        self.terminal_subscription_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Returns the invalidation token used by each PTY forwarder's local
    /// demand cache. Acquire pairs with the release increment after a
    /// connection changes the authoritative counts.
    pub(crate) fn terminal_subscription_revision(&self) -> u64 {
        self.terminal_subscription_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether at least one attached connection currently displays this pane
    /// or is a legacy full-stream consumer.
    pub(crate) fn has_terminal_subscribers(&self, pane_id: NodeId) -> bool {
        let counts = self.terminal_subscription_counts.lock().unwrap();
        counts.all_panes > 0 || counts.panes.contains_key(&pane_id)
    }

    /// Marks the crash-recovery snapshot dirty and wakes the background
    /// debounced writer (`crate::persistence::spawn_snapshot_writer`).
    /// Cheap and non-blocking -- call sites are request handlers that must
    /// never `.await` a full disk write inline on the request path (see
    /// `crate::persistence` module docs).
    ///
    /// A no-op once the session has been killed: a killed session must never
    /// get a snapshot written for it again, no matter which still-attached
    /// connection or background task calls this afterward. The refusal is
    /// part of the same atomic step that would otherwise mark the snapshot
    /// dirty, so no interleaving can leave a killed session owing a write
    /// (see [`crate::snapshot_state`]).
    pub fn request_snapshot_save(&self) {
        if self.snapshot_state.mark_dirty() {
            self.snapshot_requested.notify_one();
        }
    }

    /// Claims a pending snapshot write for the caller, returning whether
    /// there was one to claim. Used only by `crate::persistence`'s writer.
    /// Close only the background debounce coordinator. Its admitted native
    /// write still finishes before the retained task handle is joined.
    pub(crate) fn stop_snapshot_writer(&self) {
        self.snapshot_writer_stopping
            .store(true, std::sync::atomic::Ordering::Release);
        self.snapshot_writer_stop_requested.notify_one();
    }
    pub(crate) fn record_snapshot_writer_failure(&self) {
        self.snapshot_writer_failed
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub(crate) fn snapshot_writer_failed(&self) -> bool {
        self.snapshot_writer_failed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) async fn snapshot_writer_stop_requested(&self) {
        if !self
            .snapshot_writer_stopping
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.snapshot_writer_stop_requested.notified().await;
        }
    }

    pub fn take_pending_snapshot(&self) -> bool {
        self.snapshot_state.take_dirty()
    }

    /// Marks this session unrecoverable, discarding any pending write.
    /// Terminal: nothing can mark the snapshot dirty afterward.
    ///
    /// `crate::run`'s shutdown grace period (see `SHUTDOWN_GRACE_PERIOD`)
    /// deliberately keeps other attached connections alive for a short
    /// window after one connection's `KillSession` request has already reset
    /// `tree`/`panes` to empty and deleted the on-disk snapshot. Without
    /// this, a second connection's ordinary mutation (e.g. `NewPane`)
    /// landing in that window would resurrect a snapshot file for a session
    /// `handle_kill_session` already decided has nothing worth recovering.
    pub fn mark_session_killed(&self) {
        self.workspace_creation_tasks.lock().unwrap().closed = true;
        self.snapshot_state.mark_session_killed();
    }

    /// Whether a snapshot write is currently owed. Tests only -- a writer
    /// must claim the work with `take_pending_snapshot` rather than acting
    /// on this observation.
    #[cfg(test)]
    pub fn is_snapshot_dirty(&self) -> bool {
        self.snapshot_state.is_dirty()
    }

    /// Observational kill fence for snapshot admission. Persistence checks
    /// this only while retaining the snapshot write guard through disk completion.
    pub fn is_session_killed(&self) -> bool {
        self.snapshot_state.is_session_killed()
    }

    /// Drops every `restructure_undo` entry whose project no longer exists
    /// in the live tree. A project's undo slot is only ever consumed by a
    /// successful revert (`handle_revert_project_restructure`); nothing else
    /// removes it, so a project closed via `ClosePane` (or discarded by a
    /// session-recovery overwrite) would otherwise leave its full pre-
    /// restructure `Tree` clone dangling in the map for the rest of the
    /// server process's life. `NodeId`s are never reused (see
    /// `ilium_core::Tree`'s id allocator), so a stale key can never
    /// accidentally collide with a live project and get pruned by mistake.
    ///
    /// Takes a fresh tree read before the undo lock, matching apply and revert.
    /// Their undo-slot updates occur while the corresponding tree write is held.
    pub async fn prune_stale_restructure_undo(&self) {
        let tree = self.tree.read().await;
        let mut undo = self.restructure_undo.lock().await;
        undo.retain(|project_id, _| tree.get(*project_id).is_some());
        self.restructure_title_revisions
            .lock()
            .await
            .retain(|project_id, _| tree.get(*project_id).is_some());
    }
}

impl Drop for ServerState {
    /// Last-resort cleanup for every still-tracked per-connection task.
    /// `run`'s own `select!` cleanup already calls
    /// [`ServerState::abort_all_connection_tasks`] on a clean shutdown, at
    /// which point this state still has other `Arc` owners alive and this
    /// `Drop` does not run yet; it only fires once the very last
    /// `Arc<ServerState>` owner goes away. That only happens on the
    /// abnormal path this exists to guard: `run`'s own task cancelled from
    /// the outside before it reaches its normal cleanup, whose background
    /// tasks (detection loop, scheduled-input executor, snapshot writer,
    /// sound actor, config watcher) are each the *other* `Arc` owners --
    /// once `crate::task_guard::AbortOnDropHandle` stops every one of
    /// those on `run`'s own cancellation, their `Arc<ServerState>` clones
    /// release, and this `Drop` is what finally reaches the one resource
    /// (`connection_tasks`) that was never one of `run`'s own local
    /// variables and so could not be covered by that same guard.
    fn drop(&mut self) {
        self.abort_all_connection_tasks();
    }
}

/// A minimal in-process server state for unit tests across this crate: no
/// listener, no detection loop, default configuration, state files inside
/// `directory`. Shared so modules that only need a registry and an event bus
/// do not each grow their own copy of this constructor.
#[cfg(test)]
pub(crate) fn test_server_state(directory: &tempfile::TempDir) -> ServerState {
    let (sound_requests, _playback_task) = crate::sounds::spawn(
        Arc::new(crate::NoopSoundPlayer),
        crate::execution::test_general_client(),
    );
    ServerState::new(ServerStateOptions {
        session_name: "state-test".to_string(),
        session_cwd: directory.path().to_path_buf(),
        home_dir: directory.path().to_path_buf(),
        snapshot_path: directory.path().join("state-test.snapshot.json"),
        socket_path: directory.path().join("state-test.sock"),
        detection_config: DetectionConfig::default(),
        notifications_config: NotificationsConfig::default(),
        sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
        sound_requests,
        custom_signatures: Vec::new(),
        agent_debug_menu_enabled: false,
        progress_monitor_enabled: true,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn published_agent_status_is_available_to_monitoring_without_subscribers() {
        let events = ServerEvents::new();
        events.publish(ServerEvent::PaneStatusChanged {
            pane_id: NodeId(7),
            status: ilium_core::PaneStatus::from_activity(
                ilium_core::AgentClass::Codex,
                ilium_core::AgentActivity::WaitingApproval,
                None,
            ),
        });
        let log = events.monitoring.lock().unwrap();
        let observed = log.read_after(0).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].kind, ilium_ipc::MonitoringEventKind::NeedsInput);
        assert_eq!(observed[0].pane_id, Some(NodeId(7)));
    }

    #[test]
    fn monitoring_preserves_project_title_and_agent_after_the_pane_closes() {
        let events = ServerEvents::new();
        let mut tree = Tree::new();
        let project = tree
            .ensure_launch_project(PathBuf::from("/tmp/original-project"))
            .unwrap();
        let group = tree
            .ensure_project_default_group(project, "default")
            .unwrap();
        let pane = tree
            .add_pane(
                group,
                "original title",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        events.publish(ServerEvent::TreeSnapshot(tree.clone()));
        events.publish(ServerEvent::PaneStatusChanged {
            pane_id: pane,
            status: ilium_core::PaneStatus::from_activity(
                ilium_core::AgentClass::Codex,
                ilium_core::AgentActivity::WaitingApproval,
                None,
            ),
        });
        tree.remove_node(pane).unwrap();
        events.publish(ServerEvent::TreeSnapshot(tree));
        let log = events.monitoring.lock().unwrap();
        let observed = log.read_after(0).unwrap();
        assert_eq!(observed[0].project.as_deref(), Some("original-project"));
        assert_eq!(observed[0].title.as_deref(), Some("original title"));
        assert_eq!(observed[0].agent.as_deref(), Some("codex"));
    }

    #[test]
    fn published_resource_wait_change_is_available_to_monitoring() {
        let events = ServerEvents::new();
        events.publish(ServerEvent::ResourceWaitChanged {
            wait_revision: 1,
            pane_id: NodeId(7),
            reservation_id: None,
        });
        let log = events.monitoring.lock().unwrap();
        let observed = log.read_after(0).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(
            observed[0].kind,
            ilium_ipc::MonitoringEventKind::ResourceChanged
        );
    }

    fn test_state(directory: &tempfile::TempDir) -> ServerState {
        test_server_state(directory)
    }

    #[tokio::test(start_paused = true)]
    async fn monitoring_wait_coalesces_a_burst_into_one_wakeup() {
        let events = ServerEvents::new();
        let mut changes = events.subscribe_monitoring();
        events.record_monitoring(
            Some(NodeId(1)),
            ilium_ipc::MonitoringEventKind::Started,
            "started",
        );
        let waiter = tokio::spawn(async move {
            let cursor = wait_for_monitoring_change(&mut changes, MONITORING_COALESCE_WINDOW)
                .await
                .unwrap();
            (cursor, changes)
        });
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        assert!(!waiter.is_finished());
        events.record_monitoring(
            Some(NodeId(1)),
            ilium_ipc::MonitoringEventKind::Done,
            "finished",
        );
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        let (cursor, changes) = waiter.await.unwrap();
        assert_eq!(cursor, 2);
        assert!(!changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn monitoring_subscriber_is_notified_when_an_event_is_recorded() {
        let events = ServerEvents::new();
        let mut changes = events.subscribe_monitoring();
        events.record_monitoring(
            Some(NodeId(1)),
            ilium_ipc::MonitoringEventKind::Started,
            "started",
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), changes.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*changes.borrow_and_update(), 1);
    }

    #[tokio::test]
    async fn monitoring_records_new_blocking_failure_once() {
        let directory = tempfile::tempdir().unwrap();
        let state = test_state(&directory);
        state.record_blocking_error(Some(NodeId(5)), "launch", "disk full");
        state.record_blocking_error(Some(NodeId(5)), "launch", "disk full");
        let log = state.events.monitoring.lock().unwrap();
        let observed = log.read_after(0).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].kind, ilium_ipc::MonitoringEventKind::Error);
        assert_eq!(observed[0].pane_id, Some(NodeId(5)));
        assert_eq!(observed[0].summary, "disk full");
    }

    #[tokio::test]
    async fn workspace_mutation_registry_refuses_jobs_after_its_capacity() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = test_state(&directory);
        let mut releases = Vec::new();
        let (finished, mut completions) =
            tokio::sync::mpsc::channel(MAXIMUM_WORKSPACE_MUTATION_TASKS);
        for _ in 0..MAXIMUM_WORKSPACE_MUTATION_TASKS {
            let (release, wait) = tokio::sync::oneshot::channel();
            let finished = finished.clone();
            state
                .spawn_workspace_mutation_task(async move {
                    let _ = wait.await;
                    let _ = finished.send(()).await;
                })
                .expect("tasks within the configured bound should be admitted");
            releases.push(release);
        }

        let rejected_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rejected_started_task = Arc::clone(&rejected_started);
        let rejection = state.spawn_workspace_mutation_task(async move {
            rejected_started_task.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(rejection, Err(WorkspaceTaskRejection::AtCapacity));
        assert!(!rejected_started.load(std::sync::atomic::Ordering::SeqCst));

        for release in releases {
            let _ = release.send(());
        }
        for _ in 0..MAXIMUM_WORKSPACE_MUTATION_TASKS {
            completions
                .recv()
                .await
                .expect("every admitted task should finish");
        }
        tokio::task::yield_now().await;
        assert!(
            state.spawn_workspace_mutation_task(async {}).is_ok(),
            "finished tasks should release their admission slots"
        );
        state.finish_workspace_creation_tasks().await;
        assert_eq!(
            state.spawn_workspace_mutation_task(async {}),
            Err(WorkspaceTaskRejection::ShuttingDown)
        );
    }

    #[tokio::test]
    async fn broadcast_shares_large_event_payload_between_subscribers() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = test_state(&directory);
        let mut first = state.events.subscribe_shared();
        let mut second = state.events.subscribe_shared();
        let bytes = vec![0x5a; 256 * 1024];
        let expected_pointer = bytes.as_ptr();

        state.broadcast(ServerEvent::ScreenUpdate {
            pane_id: NodeId(11),
            first_sequence: 1,
            sequence: 1,
            bytes,
        });

        let first_event = first.recv().await.expect("first subscriber receives event");
        let second_event = second
            .recv()
            .await
            .expect("second subscriber receives event");
        let (first_bytes, second_bytes) = match (first_event.as_ref(), second_event.as_ref()) {
            (
                ServerEvent::ScreenUpdate {
                    bytes: first_bytes, ..
                },
                ServerEvent::ScreenUpdate {
                    bytes: second_bytes,
                    ..
                },
            ) => (first_bytes, second_bytes),
            _ => panic!("both subscribers receive the screen update"),
        };

        assert_eq!(first_bytes.as_ptr(), expected_pointer);
        assert_eq!(second_bytes.as_ptr(), expected_pointer);
        assert_eq!(first_bytes.as_ptr(), second_bytes.as_ptr());
    }

    #[tokio::test]
    async fn slow_subscriber_detects_lag_then_receives_latest_state_and_prompt() {
        let events = ServerEvents::new();
        let mut subscriber = events.subscribe_shared();
        let pane_id = NodeId(19);

        for activity_revision in 1..=(EVENT_CHANNEL_CAPACITY as u64 + 1) {
            events.publish(ServerEvent::NodeActivityChanged {
                node_id: pane_id,
                activity_revision,
            });
        }
        events.publish(ServerEvent::PanePromptSubmitted {
            pane_id,
            source: ilium_ipc::PromptSubmissionSource::Keyboard,
        });

        assert!(
            matches!(
                subscriber.recv().await,
                Err(broadcast::error::RecvError::Lagged(2))
            ),
            "the bounded ring must explicitly signal two overwritten state events"
        );
        // A connection repairs replaceable state from the authoritative
        // snapshot after Lagged, then drains this retained tail. The prompt
        // is semantic and must remain after the burst in this tail.
        let mut latest_activity_revision = None;
        let mut prompt_seen = false;
        for _ in 0..EVENT_CHANNEL_CAPACITY {
            let event = subscriber
                .recv()
                .await
                .expect("retained tail is readable after lag repair");
            match event.as_ref() {
                ServerEvent::NodeActivityChanged {
                    activity_revision, ..
                } => latest_activity_revision = Some(*activity_revision),
                ServerEvent::PanePromptSubmitted {
                    pane_id: actual, ..
                } if *actual == pane_id => {
                    prompt_seen = true;
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(
            latest_activity_revision,
            Some(EVENT_CHANNEL_CAPACITY as u64 + 1)
        );
        assert!(
            prompt_seen,
            "prompt trigger event must remain ordered after state"
        );
    }

    /// Reproduces the `KillSession` grace-period race
    /// `ServerState::session_killed` exists to close: once a session is
    /// marked killed, `request_snapshot_save` must stay a no-op regardless
    /// of how many more times a still-attached connection calls it during
    /// `crate::run`'s shutdown grace period -- otherwise a mutation that
    /// slips in during that window would resurrect a snapshot for a
    /// session `ipc::handlers::handle_kill_session` already decided has
    /// nothing worth recovering.
    #[tokio::test]
    async fn request_snapshot_save_is_a_no_op_once_the_session_is_marked_killed() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = test_state(&directory);

        state.request_snapshot_save();
        assert!(
            state.is_snapshot_dirty(),
            "an ordinary request must still be able to dirty the snapshot before any kill"
        );

        state.mark_session_killed();

        // Stands in for a second, still-attached connection's ordinary
        // mutation (e.g. `NewPane`) landing during the shutdown grace
        // period after this session was killed.
        state.request_snapshot_save();

        assert!(
            !state.is_snapshot_dirty(),
            "request_snapshot_save must not re-dirty the snapshot for an already-killed session"
        );
        assert!(
            state.is_session_killed(),
            "a refused request must leave the session killed, not merely clean"
        );
        assert!(
            !state.take_pending_snapshot(),
            "and the background writer must find no work for a killed session"
        );
    }

    #[tokio::test]
    async fn terminal_subscription_counts_follow_multi_client_replacement() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = test_state(&directory);
        let first = NodeId(11);
        let second = NodeId(12);
        let none = std::collections::HashSet::new();
        let first_only = std::collections::HashSet::from([first]);
        let both = std::collections::HashSet::from([first, second]);

        state.replace_terminal_subscriptions(false, &none, false, &first_only);
        state.replace_terminal_subscriptions(false, &none, false, &both);
        assert!(state.has_terminal_subscribers(first));
        assert!(state.has_terminal_subscribers(second));

        state.replace_terminal_subscriptions(false, &first_only, false, &none);
        assert!(state.has_terminal_subscribers(first));
        state.replace_terminal_subscriptions(false, &both, false, &none);
        assert!(!state.has_terminal_subscribers(first));
        assert!(!state.has_terminal_subscribers(second));

        state.replace_terminal_subscriptions(false, &none, true, &none);
        assert!(state.has_terminal_subscribers(NodeId(999)));
        state.replace_terminal_subscriptions(true, &none, false, &none);
        assert!(!state.has_terminal_subscribers(NodeId(999)));
    }

    // The concurrent request-versus-kill stress lives with the state machine
    // itself, in `crate::snapshot_state`: it is a property of that one
    // atomic, and testing it there needs neither a tempdir nor a whole
    // `ServerState` per iteration.
    #[tokio::test]
    async fn blocking_error_generations_reject_stale_recovery_and_scope_clears() {
        let directory = tempfile::tempdir().unwrap();
        let state = test_state(&directory);
        let first = state.begin_error_operation(Some(NodeId(4)), "new_pane");
        state.record_current_blocking_error(Some(NodeId(4)), "new_pane", first, "first failure");
        let second = state.begin_error_operation(Some(NodeId(4)), "new_pane");
        state.record_current_blocking_error(Some(NodeId(4)), "new_pane", second, "latest failure");
        state.record_blocking_error(Some(NodeId(5)), "launch", "another pane");
        state.clear_current_blocking_error(Some(NodeId(4)), "new_pane", first);
        assert_eq!(state.blocking_errors_snapshot().len(), 2);
        assert_eq!(
            state.blocking_errors_snapshot()[0].message,
            "latest failure"
        );
        state.clear_current_blocking_error(Some(NodeId(4)), "new_pane", second);
        assert_eq!(state.blocking_errors_snapshot().len(), 1);
        state.clear_blocking_error(Some(NodeId(5)), "launch");
        assert!(state.blocking_errors_snapshot().is_empty());
    }

    #[tokio::test]
    async fn blocking_errors_bound_unicode_and_report_capacity_loss() {
        let directory = tempfile::tempdir().unwrap();
        let state = test_state(&directory);
        state.record_blocking_error(None, "unicode", &"界".repeat(3000));
        let errors = state.blocking_errors_snapshot();
        assert!(errors[0].message.ends_with("(message truncated)"));
        for number in 0..4100 {
            state.record_blocking_error(Some(NodeId(number)), "launch", "failed");
        }
        let errors = state.blocking_errors_snapshot();
        assert!(errors.len() <= 4096);
        assert!(errors
            .iter()
            .any(|error| error.operation == "error_capacity"));
        state.prune_blocking_errors(&Tree::new());
        assert!(state
            .blocking_errors_snapshot()
            .iter()
            .all(|error| error.node_id.is_none()));
    }
}
