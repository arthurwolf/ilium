//! `PaneResource`: what `ilium-server` keeps in its pane registry for one
//! tree node -- either a live pty-backed terminal, or (for an editor pane)
//! just the path it points at, since editor content/editing stays
//! client-local (see ARCHITECTURE.md "Crate roles": the server only needs to know
//! "this NodeId is an editor pointing at this path" for tree persistence
//! and for other attached clients to know what's open).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ilium_core::{
    AgentClass, AgentExitOutcome, AgentProcessKey, AgentProvider, BuiltinAgentProvider, NodeId,
    PaneProgress, PaneStatus, SessionIdentityTransitionRule,
};
use ilium_ipc::ProgressMonitorStatus;
use ilium_pty::{PtyCommand, PtyError, PtySession};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

use crate::progress_monitor::{
    ProgressMonitorFence, ProgressMonitorRegistration, MAX_PROGRESS_MONITORS_PER_PANE,
};
use crate::shell_title::ShellCommandTracker;

/// Default pty size a newly-created terminal pane starts at, before the
/// client that requested it reports its real viewport via `ResizePane`.
/// `ilium_ipc::ClientRequest::NewPane` carries no size (only
/// `ResizePane` does), so the server picks a reasonable starting point
/// rather than blocking pane creation on a size the client hasn't sent
/// yet.
pub const DEFAULT_PANE_ROWS: u16 = 24;
pub const DEFAULT_PANE_COLS: u16 = 80;
/// Deliberately neutral title shown after an agent discards its conversation.
/// The next verified session may replace it through normal title inference.
pub const FRESH_AGENT_TITLE: &str = "<new>";

/// Captures the exact runtime reader and input identity without formatting or
/// copying terminal state under the registry lock.
pub(crate) async fn current_terminal_reader(
    state: &crate::state::ServerState,
    pane_id: NodeId,
) -> Option<(
    ilium_pty::PtyInput,
    ilium_pty::ScreenReader,
    watch::Receiver<()>,
)> {
    let panes = state.panes.read().await;
    let PaneResource::Terminal(runtime) = panes.get(&pane_id)? else {
        return None;
    };
    Some((
        runtime.session.input_handle(),
        runtime.session.current_screen_reader(),
        runtime.session.subscribe_screen_changed(),
    ))
}

pub(crate) async fn terminal_reader_is_current(
    state: &crate::state::ServerState,
    pane_id: NodeId,
    input: &ilium_pty::PtyInput,
) -> bool {
    let panes = state.panes.read().await;
    matches!(panes.get(&pane_id), Some(PaneResource::Terminal(runtime)) if runtime.session.input_handle().same_session(input))
}

/// Waits for an authoritative screen outside the pane registry lock. The input
/// handle fences replacement; watches are subscribed before the first attempt
/// so a resize completion cannot be lost between the read and the wait.
pub(crate) async fn read_current_terminal_screen<R>(
    state: &crate::state::ServerState,
    pane_id: NodeId,
    read: impl Fn(&vt100::Screen) -> R,
) -> Option<R> {
    let (input, mut changed, mut status) = {
        let panes = state.panes.read().await;
        let PaneResource::Terminal(runtime) = panes.get(&pane_id)? else {
            return None;
        };
        let input = runtime.session.input_handle();
        let status = input.subscribe_status();
        (input, runtime.session.subscribe_screen_changed(), status)
    };
    // A native OS resize may be uninterruptible. Bound this caller's wait,
    // without replaying input or discarding the owner's native resources.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        {
            let panes = state.panes.read().await;
            let PaneResource::Terminal(runtime) = panes.get(&pane_id)? else {
                return None;
            };
            if !runtime.session.input_handle().same_session(&input) {
                return None;
            }
            if let Some(result) = runtime.session.try_with_screen(&read) {
                return Some(result);
            }
        }
        if !matches!(input.status(), ilium_pty::OwnerStatus::Running) {
            return None;
        }
        tokio::select! {
            result = changed.changed() => { if result.is_err() { return None; } }
            result = status.changed() => { if result.is_err() { return None; } }
            () = tokio::time::sleep_until(deadline) => return None,
        }
    }
}

/// This latch is bound to a process generation, not a repaint of its dialog.
/// An accepted but interrupted attempt remains InFlight and cannot be replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoAnswerPhase {
    InFlight,
    Delivered,
    RetryableZero,
    Suppressed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoAnswerAttempt {
    pub identity: ilium_detect::AgentIdentity,
    pub key: &'static str,
    pub attempts: u8,
    pub phase: AutoAnswerPhase,
}

/// What Ilium durably knows about one automated progress-owned PTY delivery.
/// `DeliveredToPty` deliberately does not claim the agent consumed the text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProgressDeliveryState {
    #[default]
    NotQueued,
    Queued,
    Attempted,
    DeliveredToPty,
    Uncertain,
    /// The pane had no supported agent composer when the result arrived.
    /// The task result remains visible in its persisted progress report.
    NotDeliverable,
    /// An `ilium progress wait` command already returned this outcome to
    /// the agent, so typing it into the composer would only cost a second,
    /// redundant agent turn.
    CollectedByWaiter,
}

/// What the progress reconciler (`crate::progress_watchdog`) must do for one
/// monitor so that an agent waiting on it can never wait on nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressReconcileAction {
    /// Nothing is wrong, or work is still legitimately in flight.
    None,
    /// A nonterminal monitor has no live coordinator, so no future report,
    /// outcome, or notification can ever arrive for it.
    ObservationStopped { monitor_id: u64 },
    /// A settled outcome (task terminal or monitor failed) is not in the
    /// agent's composer and no task is working on putting it there.
    /// `possible_duplicate` is set when an earlier attempt may already have
    /// reached the agent.
    Redeliver {
        monitor_id: u64,
        possible_duplicate: bool,
    },
}

impl From<ProgressDeliveryState> for crate::persistence::PersistedProgressDeliveryState {
    fn from(value: ProgressDeliveryState) -> Self {
        match value {
            ProgressDeliveryState::NotQueued => Self::NotQueued,
            ProgressDeliveryState::Queued => Self::Queued,
            ProgressDeliveryState::Attempted => Self::Attempted,
            ProgressDeliveryState::DeliveredToPty => Self::DeliveredToPty,
            ProgressDeliveryState::Uncertain => Self::Uncertain,
            ProgressDeliveryState::NotDeliverable => Self::NotDeliverable,
            ProgressDeliveryState::CollectedByWaiter => Self::CollectedByWaiter,
        }
    }
}

impl From<crate::persistence::PersistedProgressDeliveryState> for ProgressDeliveryState {
    fn from(value: crate::persistence::PersistedProgressDeliveryState) -> Self {
        match value {
            crate::persistence::PersistedProgressDeliveryState::NotQueued => Self::NotQueued,
            crate::persistence::PersistedProgressDeliveryState::Queued => Self::Queued,
            crate::persistence::PersistedProgressDeliveryState::Attempted => Self::Attempted,
            crate::persistence::PersistedProgressDeliveryState::DeliveredToPty => {
                Self::DeliveredToPty
            }
            crate::persistence::PersistedProgressDeliveryState::Uncertain => Self::Uncertain,
            crate::persistence::PersistedProgressDeliveryState::NotDeliverable => {
                Self::NotDeliverable
            }
            crate::persistence::PersistedProgressDeliveryState::CollectedByWaiter => {
                Self::CollectedByWaiter
            }
        }
    }
}

/// Server-owned operational state for one accepted progress registration.
/// The pure tree carries only `latest_progress`; command and delivery state
/// stay beside the PTY because they control server-side work.
#[derive(Debug, Clone)]
pub struct ProgressMonitorRuntimeState {
    pub monitor_id: u64,
    pub command: String,
    pub interval: Duration,
    pub latest_progress: PaneProgress,
    pub result_delivery: ProgressDeliveryState,
}

/// Process-bound inputs for an off-lock cache-wait observation. Possession
/// of this snapshot alone does not authorize a provider request: its caller
/// must recheck the process and the pane binding immediately before use.
#[allow(dead_code)] // Staged for the cache-wait observation, not yet wired in.
pub(crate) struct CacheWaitSource {
    pub generation: u64,
    pub process: AgentProcessKey,
    pub process_identity: Arc<ilium_platform::process_control::PtyProcessIdentity>,
    pub session_id: String,
    pub transcript_path: PathBuf,
    pub monitor_running: bool,
}

impl ProgressMonitorRuntimeState {
    /// The task reported done/error, or the monitor itself failed.
    pub fn is_settled(&self) -> bool {
        self.latest_progress.is_terminal() || self.latest_progress.monitor_health.is_failed()
    }
}

/// One registered monitor plus the background work that serves it. Each
/// monitor owns its own probe loop, delivery task and fence, so monitors on
/// the same pane start, settle and stop independently.
struct ProgressMonitorSlot {
    state: ProgressMonitorRuntimeState,
    fence: ProgressMonitorFence,
    /// The probe loop (see `crate::progress_monitor::spawn`).
    monitor_task: Option<JoinHandle<()>>,
    /// Pause/result/resume waiter for this monitor's outcome. Separate from
    /// the probe task so probing can stop while a safe composer is still
    /// pending.
    delivery_task: Option<JoinHandle<()>>,
    /// Terminal side effects are emitted once per monitor, even if a
    /// coordinator callback is repeated after the final report was stored.
    outcome_notified: bool,
}

impl ProgressMonitorSlot {
    fn stop_tasks(&mut self) {
        if let Some(task) = self.monitor_task.take() {
            task.abort();
        }
        if let Some(task) = self.delivery_task.take() {
            task.abort();
        }
    }
}

/// What a terminal pane was spawned to run -- kept separate from
/// `ilium_ipc::NewPaneKind` (which also has an `Editor` variant that can
/// never apply to a `TerminalOrigin`) so this type has no invalid state to
/// accidentally construct. Also what the crash-recovery snapshot persists
/// per terminal pane (see `crate::persistence`), since it's exactly the
/// information needed to respawn the same kind of pane later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SavedTerminalOrigin")]
pub enum TerminalOrigin {
    /// The user's default shell (`$SHELL`, falling back to `/bin/sh`).
    PlainShell,
    /// A specific command line, run via `$SHELL -c <command_line>` so
    /// ordinary shell syntax (arguments, quoting, pipes) works without
    /// this crate needing its own shell-word-splitter.
    Command(String),
    /// A stopped agent whose resume command is retained for an explicit
    /// unfreeze. Restarting Ilium restores the pane without launching it.
    Frozen { resume_command: String },
    /// A profile identity and its non-secret provider command survive restarts.
    /// Environment values are resolved from configuration at each launch.
    CustomAgent {
        identity: ilium_core::custom_agent::CustomAgentIdentity,
        command_line: String,
        frozen: bool,
    },
}

// Read snapshots produced before and during the restore rollout. Unknown
// routes remain stopped, so a rollback cannot silently choose an account.
#[derive(Deserialize)]
enum SavedTerminalOrigin {
    PlainShell,
    Command(String),
    Frozen {
        resume_command: String,
    },
    DirectAgent {
        command_line: String,
        frozen: bool,
    },
    UnboundAgentResume {
        resume_command: String,
    },
    CustomAgent {
        identity: ilium_core::custom_agent::CustomAgentIdentity,
        command_line: String,
        frozen: bool,
    },
}

impl From<SavedTerminalOrigin> for TerminalOrigin {
    fn from(saved: SavedTerminalOrigin) -> Self {
        match saved {
            SavedTerminalOrigin::PlainShell => Self::PlainShell,
            SavedTerminalOrigin::Command(command)
            | SavedTerminalOrigin::DirectAgent {
                command_line: command,
                frozen: false,
            } => Self::Command(command),
            SavedTerminalOrigin::Frozen { resume_command }
            | SavedTerminalOrigin::UnboundAgentResume { resume_command }
            | SavedTerminalOrigin::DirectAgent {
                command_line: resume_command,
                frozen: true,
            } => Self::Frozen { resume_command },
            SavedTerminalOrigin::CustomAgent {
                identity,
                command_line,
                frozen,
            } => Self::CustomAgent {
                identity,
                command_line,
                frozen,
            },
        }
    }
}

impl TerminalOrigin {
    /// The name a freshly-created pane is given in the tree when the
    /// client didn't otherwise specify one (`ilium_ipc::ClientRequest::NewPane`
    /// carries no title -- naming/renaming is a separate, later concern
    /// handled by `RenameNode` and, client-side, title inference).
    pub fn default_pane_name(&self) -> &str {
        match self {
            TerminalOrigin::PlainShell => "shell",
            TerminalOrigin::Command(command_line) => command_line,
            TerminalOrigin::Frozen { .. } => "frozen agent",
            TerminalOrigin::CustomAgent { identity, .. } => &identity.profile_id,
        }
    }

    /// Name shown after a known session is invalidated. Standard persisted
    /// resume commands drop their now-stale ID; arbitrary user commands keep
    /// their exact launch text. Routed through the shared
    /// `BuiltinAgentProvider` registry (rather than one hardcoded prefix
    /// literal per provider) so a new registry entry does not also need a
    /// matching branch here -- see CLAUDE.md's registry-not-if/else rule.
    pub fn pane_name_without_stale_session(&self) -> &str {
        match self {
            TerminalOrigin::Command(command) => BuiltinAgentProvider::resume_binding(command)
                .map(|(provider, _session_id)| provider.command_line())
                .unwrap_or_else(|| self.default_pane_name()),
            TerminalOrigin::PlainShell => self.default_pane_name(),
            TerminalOrigin::Frozen { .. } => self.default_pane_name(),
            TerminalOrigin::CustomAgent { .. } => self.default_pane_name(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourceInstructionNotice {
    Available,
    Changed,
    Removed,
}

/// One live pty-backed terminal pane: the pty session itself, what it was
/// spawned to run, this pane's adaptive detection schedule, and the
/// background task that forwards its raw output bytes to attached clients.
pub struct TerminalPaneRuntime {
    pub session: PtySession,
    /// Durable refusal token for an Ilium-owned linked checkout.
    pub(crate) custody_ticket: Option<crate::workspace_custody::CustodyTicket>,
    /// Serializes semantic input for this pane across the gap between an
    /// automated text write and its later Enter. Other panes remain usable.
    pub input_gate: std::sync::Arc<Mutex<()>>,
    pub origin: TerminalOrigin,
    /// The agent origin retained while a missing worktree is represented by
    /// a safe project-root shell. Snapshots keep this instead of persisting
    /// the fallback shell as the user's intended pane.
    pub deferred_workspace_origin: Option<TerminalOrigin>,
    /// A validated worktree could not be found at restore time. Automated
    /// input producers must not deliver workspace-targeted text to the shell.
    pub missing_workspace: Option<String>,
    /// Persisted monitors remain authored state while their worktree is
    /// missing. They must survive subsequent snapshots without probing or
    /// delivering their commands in the fallback shell.
    pub(crate) deferred_progress_monitors: Vec<crate::persistence::PersistedProgressMonitor>,
    pub shell_command_tracker: Option<ShellCommandTracker>,
    /// Observes submitted agent slash commands only so an in-process
    /// `/resume`-style transition can invalidate launch-time identity before
    /// discovery sees the replacement transcript. It is never used to infer
    /// an ID from content.
    pub session_command_tracker: ShellCommandTracker,
    /// Unbounded exact agent composer evidence, separate from 4096-byte
    /// shell-command title reconstruction.
    pub agent_prompt_tracker: crate::agent_prompt::AgentPromptTracker,
    /// While true, launch arguments describe the pre-transition session and
    /// are forbidden as identity evidence. Only a PID-held transcript can
    /// resolve the new session and clear this flag.
    pub is_session_identity_invalidated: bool,
    /// Session ID cleared by an in-process transition. The same agent PID may
    /// briefly retain its old transcript descriptor while `/resume` switches
    /// sessions, so this ID stays inadmissible until a different verified ID
    /// is found or a replacement process takes ownership.
    pub invalidated_session_id: Option<String>,
    /// Connects the input event that invalidated a session to the later
    /// verified replacement identity, even when discovery needs several
    /// asynchronous ticks to observe the provider's new transcript.
    pub pending_session_transition_correlation_id: Option<String>,
    /// UUID supplied by ilium to an exact fresh `claude` launch. It is not
    /// published or persisted as an active session until detection confirms
    /// that this pane actually owns a live Claude process.
    pub pending_generated_session_id: Option<String>,
    /// Changes whenever the pane's visible agent conversation is reset.
    /// Title workers carry this through IPC so an older result cannot rename
    /// the newly-fresh pane after `/clear`.
    pub title_generation: u64,
    /// Edge detector for provider-specific fresh screens. A fresh screen can
    /// persist for many detection ticks, but it must reset titles once only.
    pub is_showing_fresh_agent_screen: bool,
    /// Durable goal ownership confirmed for this exact detected agent process.
    /// An inconclusive screen sample retains it; explicit completion,
    /// `/goal clear`, or a different PID/class removes it so one process can never
    /// leak its flag into a replacement CLI in the same terminal pane.
    pub confirmed_goal_owner: Option<ConfirmedGoalOwner>,
    /// Last evidence that produced the status currently displayed in the
    /// tree. Replayed to new clients independently of optional debug logs.
    pub detection_evidence: Option<ilium_ipc::PaneDetectionEvidence>,
    pub detection_schedule: DetectionSchedule,
    /// This pane's agent session/thread ID, once `crate::session_id`
    /// discovers one. Rechecked while an agent is detected because `/resume`
    /// can replace the active session inside an existing terminal pane.
    pub session_id: Option<String>,
    /// Agent class that owned `session_id`; prevents a later different CLI in
    /// the same terminal from inheriting stale identity.
    pub session_agent_class: Option<AgentClass>,
    /// Most recently detected live agent process, independent of whether
    /// transcript discovery has accepted a session identity for it. Agent
    /// input and lifecycle diagnostics need this PID even during unresolved
    /// or invalidated session windows.
    pub detected_agent_process_id: Option<u32>,
    /// Most recently verified agent class from the live process tree. This is
    /// intentionally independent of `session_agent_class`: a newly-launched
    /// CLI can expose its prompt before transcript discovery has accepted an
    /// identity, letting initial prompt delivery prefer a process-confirmed
    /// provider when it has already arrived.
    pub detected_agent_class: Option<AgentClass>,
    /// One raw Idle sample after an active turn is provisional. The next
    /// coherent sample must also be Idle before completion becomes unread.
    pub pending_idle_confirmation: bool,
    pub agent_process_key: Option<AgentProcessKey>,
    /// Same-provider interpreter ancestors previously proven to launch a live
    /// owner. Keep across child replacements; detection prunes exact old births.
    pub agent_launcher_ancestors: Vec<AgentProcessKey>,
    pub agent_generation: u64,
    /// Coalesced resource-instruction change for this invocation. The serial
    /// fences clearing a delivery against a newer concurrently observed change.
    pub(crate) pending_resource_notice: Option<(u64, ResourceInstructionNotice)>,
    pub(crate) resource_notice_serial: u64,
    /// At most one actor and one coalescing mailbox for detection follow-ups.
    detection_effects: Option<crate::detection_effects::DetectionEffects>,
    pub(crate) detection_completion: crate::detection_effects::CompletionEpoch,
    pub agent_input_available: bool,
    /// Invalidates admitted automated delivery when this invocation exits or
    /// is replaced. Manual input still awaits its receipt for recovery.
    pub agent_input_cancel: watch::Sender<u64>,
    pub verified_agent_exit: Option<VerifiedAgentExit>,
    pub(crate) authored_title_receipt: Option<crate::title_eligibility::AuthoredRequestReceipt>,
    pub last_agent_prompt: Option<String>,
    pub latest_agent_prompt_unavailable: bool,
    /// Unfenced legacy transcript reports are bootstrap-only after input.
    pub legacy_prompt_fallback_blocked: bool,
    /// Latest manual Enter eligible for a provider transcript correction.
    pub prompt_transcript_epoch: Option<PromptTranscriptEpoch>,
    pub session_process_started_at_unix_seconds: Option<u64>,
    pub session_process_identity_inode: Option<u64>,
    /// Revisit Claude session evidence periodically without tying I/O to every screen refresh.
    pub next_claude_session_recheck: Instant,
    /// Held while the session binding is cached, so PID reuse cannot recreate
    /// ownership even if the replacement has the same kernel start tick.
    pub session_process_identity: Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
    /// Exact detected process that owned `session_id`. A replacement process
    /// may safely use its own startup arguments even when the previous agent
    /// invalidated launch-time identity with an in-process session command.
    pub session_process_id: Option<u32>,
    /// Transcript path verified alongside `session_id` by an exact-PID
    /// descriptor. Replayed to clients as a hint; never trusted without
    /// client-side re-verification.
    pub session_transcript_path: Option<std::path::PathBuf>,
    /// A generation-bound attempt. Unconfirmed or partial delivery suppresses
    /// repeats; only a verified zero-byte failure can permit one retry.
    pub auto_answer_attempt: Option<AutoAnswerAttempt>,
    auto_answer_task: Option<JoinHandle<()>>,
    /// Forwards `session.subscribe_output_bytes()` chunks to the session's
    /// broadcast channel as `ServerEvent::ScreenUpdate` frames. Owned here
    /// so closing this pane has a single, unambiguous place to cancel it
    /// (see `CLAUDE.md`'s async-task-ownership rule) -- `abort_background_tasks`
    /// is the only way this handle is ever touched after creation.
    forward_task: Option<JoinHandle<()>>,
    /// One cancellable task that waits for a newly-launched agent's visible
    /// composer before submitting its one-shot initial request. It is owned by
    /// the pane so closing the pane or manually typing into it cannot leave a
    /// delayed prompt writing into a reused terminal.
    initial_prompt_task: Option<JoinHandle<()>>,
    /// Waits for an `ilium new-pane` command to exit, then hands the actual
    /// close to a separate task. Pane-owned so closing the pane cancels it.
    close_on_exit_task: Option<JoinHandle<()>>,
    /// Every monitor registered on this pane, in registration order.
    progress_monitors: Vec<ProgressMonitorSlot>,
    /// Held `ilium progress wait` requests. Each waiter's reply channel ends
    /// with its client connection, which is how a settle detects that no
    /// waiter is left to receive the outcome.
    progress_waiters: Vec<ProgressWaiter>,
    /// Live status-line delivery for the current Antigravity invocation.
    pub antigravity_statusline_generation: u64,
    antigravity_statusline_delivery_task: Option<JoinHandle<()>>,
    /// Serializes registration and clear with the final readiness check and
    /// full text-to-Enter submission of progress-owned effects.
    pub progress_effect_gate: std::sync::Arc<Mutex<()>>,
}

impl TerminalPaneRuntime {
    pub fn new(
        session: PtySession,
        origin: TerminalOrigin,
        pending_generated_session_id: Option<String>,
        initial_poll_interval: Duration,
    ) -> Self {
        Self {
            session,
            custody_ticket: None,
            input_gate: std::sync::Arc::new(Mutex::new(())),
            shell_command_tracker: matches!(&origin, TerminalOrigin::PlainShell)
                .then(ShellCommandTracker::default),
            session_command_tracker: ShellCommandTracker::default(),
            agent_prompt_tracker: crate::agent_prompt::AgentPromptTracker::default(),
            is_session_identity_invalidated: false,
            invalidated_session_id: None,
            pending_session_transition_correlation_id: None,
            pending_generated_session_id,
            title_generation: 0,
            is_showing_fresh_agent_screen: false,
            confirmed_goal_owner: None,
            detection_evidence: None,
            origin,
            deferred_workspace_origin: None,
            missing_workspace: None,
            deferred_progress_monitors: Vec::new(),
            detection_schedule: DetectionSchedule {
                // Checked on the very next detection tick rather than
                // waiting a full interval -- a freshly-spawned pane's
                // status (e.g. "is this actually an agent CLI") is not
                // yet known and should resolve promptly.
                next_due: Instant::now(),
                launched_at: Instant::now(),
                current_interval: initial_poll_interval,
                client_focused: false,
                last_forced: None,
                request_generation: 0,
                wake_on_output: false,
                last_output_wake: None,
                identity_system_generation: None,
                cached_identity: None,
                cached_screen_classification: None,
            },
            session_id: None,
            session_agent_class: None,
            detected_agent_process_id: None,
            detected_agent_class: None,
            pending_idle_confirmation: false,
            agent_process_key: None,
            agent_launcher_ancestors: Vec::new(),
            agent_generation: 0,
            pending_resource_notice: None,
            resource_notice_serial: 0,
            detection_effects: None,
            detection_completion: crate::detection_effects::CompletionEpoch::default(),
            agent_input_available: false,
            agent_input_cancel: watch::channel(0).0,
            verified_agent_exit: None,
            authored_title_receipt: None,
            last_agent_prompt: None,
            latest_agent_prompt_unavailable: false,
            legacy_prompt_fallback_blocked: false,
            prompt_transcript_epoch: None,
            session_process_started_at_unix_seconds: None,
            session_process_identity_inode: None,
            next_claude_session_recheck: Instant::now(),
            session_process_identity: None,
            session_process_id: None,
            session_transcript_path: None,
            auto_answer_attempt: None,
            auto_answer_task: None,
            forward_task: None,
            initial_prompt_task: None,
            close_on_exit_task: None,
            progress_monitors: Vec::new(),
            progress_waiters: Vec::new(),
            antigravity_statusline_generation: 0,
            antigravity_statusline_delivery_task: None,
            progress_effect_gate: std::sync::Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn adopt_agent_process(
        &mut self,
        identity: &ilium_detect::AgentIdentity,
    ) -> Result<bool, &'static str> {
        let key = agent_process_key(identity);
        if self
            .agent_process_key
            .as_ref()
            .is_some_and(|current| is_same_agent_process(current, &key))
        {
            return Ok(false);
        }
        // A launcher and the agent it starts share a class and a start second;
        // detection can report either one. Moving between them is a hand-off of
        // the same invocation, not a replacement, so the session quarantine and
        // the session's owning PID follow it.
        if let Some(previous_process_id) = self
            .agent_process_key
            .as_ref()
            .filter(|current| is_launcher_handoff(current, &key))
            .map(|current| current.process_id)
        {
            if self.session_process_id == Some(previous_process_id) {
                self.session_process_id = Some(key.process_id);
            }
            self.agent_process_key = Some(key);
            return Ok(false);
        }
        let next = self
            .agent_generation
            .checked_add(1)
            .ok_or("agent invocation generation exhausted")?;
        let replaced = self.agent_process_key.is_some();
        self.agent_generation = next;
        self.pending_resource_notice = None;
        self.agent_process_key = Some(key);
        self.agent_input_available = false;
        self.agent_input_cancel
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        self.verified_agent_exit = None;
        self.authored_title_receipt = None;
        self.last_agent_prompt = None;
        self.latest_agent_prompt_unavailable = false;
        self.prompt_transcript_epoch = None;
        self.agent_prompt_tracker.reset();
        self.pending_idle_confirmation = false;
        self.cancel_auto_answer_task();
        self.auto_answer_attempt = None;
        if replaced {
            self.legacy_prompt_fallback_blocked = true;
            self.pending_generated_session_id = None;
            self.is_session_identity_invalidated = false;
            self.invalidated_session_id = None;
            self.pending_session_transition_correlation_id = None;
            self.session_command_tracker.reset_pending_line();
            self.cancel_agent_owned_delivery();
        }
        Ok(replaced)
    }

    pub(crate) fn record_verified_agent_exit(
        &mut self,
        expected_generation: u64,
        expected_process: &AgentProcessKey,
        outcome: AgentExitOutcome,
        signal_name: Option<&str>,
    ) -> bool {
        if self.agent_generation != expected_generation
            || self.agent_process_key.as_ref() != Some(expected_process)
            || self.verified_agent_exit.is_some()
        {
            return false;
        }
        self.verified_agent_exit = Some(VerifiedAgentExit {
            generation: expected_generation,
            process: expected_process.clone(),
            outcome,
            signal_name: signal_name.map(str::to_owned),
        });
        self.agent_input_available = false;
        self.agent_input_cancel
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        self.pending_idle_confirmation = false;
        // A confirmed Enter may still be in the provider's transcript write
        // queue. Keep its epoch for a same-process historical CAS result.
        self.cancel_agent_owned_delivery();
        self.detection_schedule.identity_system_generation = None;
        self.detection_schedule.cached_screen_classification = None;
        let now = Instant::now();
        crate::detection::force_check(&mut self.detection_schedule, now);
        self.detection_schedule.next_due = now;
        true
    }

    /// Queue bounded follow-up work without awaiting shared execution or
    /// persistence capacity inside the all-pane detection sweep.
    pub(crate) fn request_detection_effects(
        &mut self,
        state: &std::sync::Arc<crate::state::ServerState>,
        pane_id: NodeId,
        check_title: bool,
        deliver_prompt: bool,
    ) {
        if !check_title && !deliver_prompt {
            return;
        }
        let input = self.session.input_handle();
        if !self
            .detection_effects
            .as_ref()
            .is_some_and(|effects| effects.matches(self.agent_generation, &input))
        {
            self.detection_effects = Some(crate::detection_effects::DetectionEffects::start(
                state,
                pane_id,
                self.agent_generation,
                input,
            ));
        }
        if let Some(effects) = &self.detection_effects {
            effects.request(
                check_title,
                deliver_prompt,
                self.detection_completion.current(),
            );
        }
    }

    pub(crate) fn invalidate_detection_completion(&mut self) {
        self.detection_completion.invalidate();
    }

    pub(crate) fn retire_detection_completion(&mut self) {
        self.detection_completion.retire_submission();
    }

    pub(crate) fn cancel_agent_owned_delivery(&mut self) {
        self.invalidate_detection_completion();
        self.detection_effects = None;
        self.cancel_initial_prompt_delivery();
        self.cancel_progress_delivery_tasks();
        self.cancel_auto_answer_task();
        if let Some(task) = self.antigravity_statusline_delivery_task.take() {
            task.abort();
        }
        for slot in &mut self.progress_monitors {
            slot.state.result_delivery = match slot.state.result_delivery {
                ProgressDeliveryState::Queued => ProgressDeliveryState::NotDeliverable,
                ProgressDeliveryState::Attempted => ProgressDeliveryState::Uncertain,
                other => other,
            };
        }
    }

    /// A negative process scan never proves exit, but it cannot authorize
    /// automated input. The caller supplies a fresh, session-bound scan for
    /// each body and Enter; this pure check runs under the pane registry guard.
    pub(crate) fn automated_agent_input_rejection(
        &self,
        status: &PaneStatus,
        observation: Option<&crate::foreground_observation::ProbeObservation>,
    ) -> Option<String> {
        let Some(owner) = self.agent_process_key.as_ref() else {
            return status
                .known_agent_state()
                .map(|_| "agent ownership is not established".to_string());
        };
        if self.missing_workspace.is_some()
            || !self.agent_input_available
            || self.verified_agent_exit.is_some()
            || status
                .agent_state()
                .is_none_or(|agent| agent.class != owner.class)
            || self
                .detection_schedule
                .cached_identity
                .as_ref()
                .is_none_or(|identity| agent_process_key(identity) != *owner)
        {
            return Some("historical agent identity does not authorize terminal input".to_string());
        }
        if matches!(&self.origin, TerminalOrigin::PlainShell)
            && observation
                .filter(|observed| observed.same_runtime(self))
                .and_then(|observed| observed.shell_owns_terminal())
                != Some(false)
        {
            return Some("agent foreground ownership is unavailable".to_string());
        }
        if !observation.is_some_and(|observed| observed.current_agent_identity(self)) {
            return Some("fresh agent process identity could not be confirmed".to_string());
        }
        None
    }

    /// Installs the output forwarder only after this runtime is present in
    /// the pane registry. A command can print its first line immediately on
    /// spawn; starting the forwarder before registration would let a Text
    /// Trigger observe that line but fail to write its reply into a runtime
    /// which has not yet become addressable.
    pub fn set_forward_task(&mut self, task: JoinHandle<()>) {
        if let Some(previous_task) = self.forward_task.replace(task) {
            previous_task.abort();
        }
    }

    /// Installs the pane-owned waiter that closes the pane after its command exits.
    pub fn set_close_on_exit_task(&mut self, task: JoinHandle<()>) {
        if let Some(previous_task) = self.close_on_exit_task.replace(task) {
            previous_task.abort();
        }
    }

    /// Installs the pane-owned waiter for a one-shot initial agent prompt.
    pub fn set_initial_prompt_task(&mut self, task: JoinHandle<()>) {
        if let Some(previous_task) = self.initial_prompt_task.replace(task) {
            previous_task.abort();
        }
    }

    /// Cancels a not-yet-submitted automatic prompt once the user starts
    /// interacting with this newly-created terminal themselves.
    pub fn cancel_initial_prompt_delivery(&mut self) {
        if let Some(task) = self.initial_prompt_task.take() {
            task.abort();
        }
    }

    pub fn set_auto_answer_task(&mut self, task: JoinHandle<()>) {
        if let Some(previous) = self.auto_answer_task.replace(task) {
            previous.abort();
        }
    }

    pub fn cancel_auto_answer_task(&mut self) {
        if let Some(task) = self.auto_answer_task.take() {
            task.abort();
        }
    }

    pub fn set_antigravity_statusline_delivery(&mut self, task: JoinHandle<()>) {
        if let Some(previous) = self.antigravity_statusline_delivery_task.replace(task) {
            previous.abort();
        }
    }

    pub fn cancel_antigravity_statusline_delivery(&mut self, generation: u64) {
        self.antigravity_statusline_generation = generation;
        if let Some(task) = self.antigravity_statusline_delivery_task.take() {
            task.abort();
        }
    }

    fn progress_slot(&self, monitor_id: u64) -> Option<&ProgressMonitorSlot> {
        self.progress_monitors
            .iter()
            .find(|slot| slot.state.monitor_id == monitor_id)
    }

    fn progress_slot_mut(&mut self, monitor_id: u64) -> Option<&mut ProgressMonitorSlot> {
        self.progress_monitors
            .iter_mut()
            .find(|slot| slot.state.monitor_id == monitor_id)
    }

    /// Every monitor registered on this pane, in registration order.
    pub fn progress_monitors(&self) -> impl Iterator<Item = &ProgressMonitorRuntimeState> {
        self.progress_monitors.iter().map(|slot| &slot.state)
    }

    /// Read only facts already established by agent detection. A monitor may
    /// run independently of an agent wait, so its state stays a separate fact.
    #[allow(dead_code)] // Staged for the cache-wait observation, not yet wired in.
    pub(crate) fn cache_wait_source(&self) -> Option<CacheWaitSource> {
        let process = self.agent_process_key.as_ref()?;
        if self.is_session_identity_invalidated
            || self.verified_agent_exit.is_some()
            || self.session_agent_class.as_ref() != Some(&process.class)
            || self.session_process_id != Some(process.process_id)
            || self.session_process_started_at_unix_seconds != Some(process.started_at_unix_seconds)
            || !matches!(process.class, AgentClass::Claude | AgentClass::Codex)
        {
            return None;
        }
        Some(CacheWaitSource {
            generation: self.agent_generation,
            process: process.clone(),
            process_identity: self.session_process_identity.clone()?,
            session_id: self.session_id.clone()?,
            transcript_path: self.session_transcript_path.clone()?,
            monitor_running: self
                .progress_monitors()
                .any(|monitor| !monitor.is_settled()),
        })
    }

    /// Recheck after I/O; a resumed session or replaced process cannot reuse
    /// evidence collected for its predecessor. Monitor liveness is returned
    /// afresh by `cache_wait_source`, never trusted from an earlier snapshot.
    #[allow(dead_code)] // Staged for the cache-wait observation, not yet wired in.
    pub(crate) fn cache_wait_source_is_current(&self, source: &CacheWaitSource) -> bool {
        self.cache_wait_source().is_some_and(|current| {
            current.generation == source.generation
                && current.process == source.process
                && Arc::ptr_eq(&current.process_identity, &source.process_identity)
                && current.session_id == source.session_id
                && current.transcript_path == source.transcript_path
        })
    }

    pub fn progress_monitor(&self, monitor_id: u64) -> Option<&ProgressMonitorRuntimeState> {
        self.progress_slot(monitor_id).map(|slot| &slot.state)
    }

    pub fn progress_monitor_mut(
        &mut self,
        monitor_id: u64,
    ) -> Option<&mut ProgressMonitorRuntimeState> {
        self.progress_slot_mut(monitor_id)
            .map(|slot| &mut slot.state)
    }

    pub fn progress_monitor_ids(&self) -> Vec<u64> {
        self.progress_monitors
            .iter()
            .map(|slot| slot.state.monitor_id)
            .collect()
    }

    /// The latest report of every monitor, in registration order: the value
    /// the pure tree mirrors for this pane.
    pub fn progress_reports(&self) -> Vec<PaneProgress> {
        self.progress_monitors
            .iter()
            .map(|slot| slot.state.latest_progress.clone())
            .collect()
    }

    /// Installs one monitor's probe-loop task. A task for a monitor that was
    /// cleared in the meantime is aborted at once.
    pub fn set_progress_monitor_task(&mut self, monitor_id: u64, task: JoinHandle<()>) {
        match self.progress_slot_mut(monitor_id) {
            Some(slot) => {
                if let Some(previous_task) = slot.monitor_task.replace(task) {
                    previous_task.abort();
                }
            }
            None => task.abort(),
        }
    }

    pub fn set_progress_delivery_task(&mut self, monitor_id: u64, task: JoinHandle<()>) {
        match self.progress_slot_mut(monitor_id) {
            Some(slot) => {
                if let Some(previous_task) = slot.delivery_task.replace(task) {
                    previous_task.abort();
                }
            }
            None => task.abort(),
        }
    }

    fn is_task_live(task: Option<&JoinHandle<()>>) -> bool {
        task.is_some_and(|task| !task.is_finished())
    }

    /// Classifies one monitor for the periodic reconciler. Pure and cheap:
    /// it only reads task liveness and persisted delivery state, so it can
    /// run under the pane registry read guard and be re-evaluated under the
    /// write guard before acting.
    pub(crate) fn progress_reconcile_action(&self, monitor_id: u64) -> ProgressReconcileAction {
        let Some(slot) = self.progress_slot(monitor_id) else {
            return ProgressReconcileAction::None;
        };
        if !slot.fence.is_current() {
            return ProgressReconcileAction::None;
        }
        let is_monitor_task_live = Self::is_task_live(slot.monitor_task.as_ref());
        if !slot.state.is_settled() {
            return if is_monitor_task_live {
                ProgressReconcileAction::None
            } else {
                ProgressReconcileAction::ObservationStopped { monitor_id }
            };
        }
        // The monitor task also awaits the live delivery of its own outcome.
        if is_monitor_task_live || Self::is_task_live(slot.delivery_task.as_ref()) {
            return ProgressReconcileAction::None;
        }
        let has_supported_composer = self
            .detected_agent_class
            .as_ref()
            .and_then(ilium_core::AgentClass::provider)
            .is_some();
        if !has_supported_composer {
            return ProgressReconcileAction::None;
        }
        match slot.state.result_delivery {
            ProgressDeliveryState::DeliveredToPty | ProgressDeliveryState::CollectedByWaiter => {
                ProgressReconcileAction::None
            }
            ProgressDeliveryState::NotQueued
            | ProgressDeliveryState::Queued
            | ProgressDeliveryState::NotDeliverable => ProgressReconcileAction::Redeliver {
                monitor_id,
                possible_duplicate: false,
            },
            ProgressDeliveryState::Attempted | ProgressDeliveryState::Uncertain => {
                ProgressReconcileAction::Redeliver {
                    monitor_id,
                    possible_duplicate: true,
                }
            }
        }
    }

    /// Makes an unfinished delivery retryable again. Only the reconciler
    /// calls this, after `progress_reconcile_action` said `Redeliver`.
    pub(crate) fn requeue_progress_delivery(&mut self, monitor_id: u64) {
        if let Some(slot) = self.progress_slot_mut(monitor_id) {
            slot.state.result_delivery = ProgressDeliveryState::Queued;
        }
    }

    #[cfg(test)]
    // Its callers are Unix-only tests.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn cancel_progress_delivery_task(&mut self, monitor_id: u64) {
        if let Some(task) = self
            .progress_slot_mut(monitor_id)
            .and_then(|slot| slot.delivery_task.take())
        {
            task.abort();
        }
    }

    fn cancel_progress_delivery_tasks(&mut self) {
        for slot in &mut self.progress_monitors {
            if let Some(task) = slot.delivery_task.take() {
                task.abort();
            }
        }
    }

    /// Stops one monitor's probe and delivery tasks, keeping its
    /// registration and latest report as evidence.
    pub fn stop_progress_monitor_tasks(&mut self, monitor_id: u64) {
        if let Some(slot) = self.progress_slot_mut(monitor_id) {
            slot.stop_tasks();
        }
    }

    /// Stops all automated progress work without discarding the accepted
    /// registrations, sticky terminal evidence, or fences. Used by the
    /// global feature switch; explicit clear remains the destructive action.
    pub fn stop_progress_tasks_preserving_state(&mut self) {
        for slot in &mut self.progress_monitors {
            slot.stop_tasks();
        }
    }

    /// A settled monitor whose outcome needs no further work: its tasks have
    /// ended and its result was handed over (or cannot be). A new
    /// registration may retire it, as the former single monitor slot was
    /// overwritten by the next `set`.
    fn is_progress_monitor_retirable(&self, slot: &ProgressMonitorSlot, command: &str) -> bool {
        slot.state.is_settled()
            && !Self::is_task_live(slot.monitor_task.as_ref())
            && !Self::is_task_live(slot.delivery_task.as_ref())
            && (slot.state.command == command
                || self.progress_reconcile_action(slot.state.monitor_id)
                    == ProgressReconcileAction::None)
    }

    /// Whether a registration of `command` fits, counting the monitors it
    /// would retire.
    pub fn has_progress_monitor_capacity_for(&self, command: &str) -> bool {
        let kept = self
            .progress_monitors
            .iter()
            .filter(|slot| !self.is_progress_monitor_retirable(slot, command))
            .count();
        kept < MAX_PROGRESS_MONITORS_PER_PANE
    }

    /// Removes the retirable settled monitors before `command` is
    /// registered. Returns their ids.
    pub fn retire_settled_progress_monitors(&mut self, command: &str) -> Vec<u64> {
        let retired: Vec<u64> = self
            .progress_monitors
            .iter()
            .filter(|slot| self.is_progress_monitor_retirable(slot, command))
            .map(|slot| slot.state.monitor_id)
            .collect();
        for monitor_id in &retired {
            self.cancel_progress_monitor(*monitor_id);
        }
        retired
    }

    /// Commits an already-preflighted registration beside the pane's other
    /// monitors. The caller must hold the pane's `progress_effect_gate`,
    /// making the addition atomic with respect to any delivery's final
    /// validation and delayed Enter.
    pub fn install_progress_monitor(
        &mut self,
        registration: ProgressMonitorRegistration,
    ) -> Result<ProgressMonitorFence, String> {
        registration.validate().map_err(|error| error.to_string())?;
        if self.progress_slot(registration.monitor_id).is_some() {
            return Err(format!(
                "progress monitor {} is already registered on this pane",
                registration.monitor_id
            ));
        }
        if self.progress_monitors.len() >= MAX_PROGRESS_MONITORS_PER_PANE {
            return Err(format!(
                "this pane already has {MAX_PROGRESS_MONITORS_PER_PANE} progress monitors"
            ));
        }
        let fence = ProgressMonitorFence::activate(registration.monitor_id)
            .map_err(|error| error.to_string())?;
        self.progress_monitors.push(ProgressMonitorSlot {
            state: ProgressMonitorRuntimeState {
                monitor_id: registration.monitor_id,
                command: registration.command,
                interval: registration.interval,
                latest_progress: registration.initial_progress,
                result_delivery: ProgressDeliveryState::NotQueued,
            },
            fence: fence.clone(),
            monitor_task: None,
            delivery_task: None,
            outcome_notified: false,
        });
        Ok(fence)
    }

    /// True while `monitor_id` is registered here and has not been cleared.
    pub fn is_current_progress_monitor(&self, monitor_id: u64) -> bool {
        self.progress_slot(monitor_id)
            .is_some_and(|slot| slot.fence.is_current())
    }

    pub fn update_progress_monitor_progress(
        &mut self,
        monitor_id: u64,
        progress: PaneProgress,
    ) -> bool {
        if progress.monitor_id != monitor_id || !self.is_current_progress_monitor(monitor_id) {
            return false;
        }
        let Some(slot) = self.progress_slot_mut(monitor_id) else {
            return false;
        };
        slot.state.latest_progress = progress;
        true
    }

    /// Records that an `ilium progress wait` command returned this settled
    /// outcome to the agent. Returns whether the composer notification was
    /// suppressed: `false` when it was already written (or may have been),
    /// so the agent must treat a later notice as a duplicate.
    pub fn collect_progress_outcome_by_waiter(&mut self, monitor_id: u64) -> Result<bool, String> {
        if !self.is_current_progress_monitor(monitor_id) {
            return Err(format!(
                "progress monitor {monitor_id} is not registered on this pane"
            ));
        }
        let Some(slot) = self.progress_slot_mut(monitor_id) else {
            return Err("progress monitor was cleared".to_string());
        };
        if !slot.state.is_settled() {
            return Err(format!("progress monitor {monitor_id} has not settled yet"));
        }
        match slot.state.result_delivery {
            ProgressDeliveryState::NotQueued
            | ProgressDeliveryState::Queued
            | ProgressDeliveryState::NotDeliverable
            | ProgressDeliveryState::CollectedByWaiter => {
                slot.state.result_delivery = ProgressDeliveryState::CollectedByWaiter;
                Ok(true)
            }
            ProgressDeliveryState::Attempted
            | ProgressDeliveryState::DeliveredToPty
            | ProgressDeliveryState::Uncertain => Ok(false),
        }
    }

    /// Undoes a waiter claim when every waiter disconnected before the
    /// outcome reached it, so the normal composer delivery runs instead.
    pub(crate) fn release_progress_outcome_from_waiter(&mut self, monitor_id: u64) {
        if !self.is_current_progress_monitor(monitor_id) {
            return;
        }
        if let Some(slot) = self.progress_slot_mut(monitor_id) {
            if slot.state.result_delivery == ProgressDeliveryState::CollectedByWaiter {
                slot.state.result_delivery = ProgressDeliveryState::NotQueued;
            }
        }
    }

    pub fn claim_progress_outcome_notification(&mut self, monitor_id: u64) -> bool {
        if !self.is_current_progress_monitor(monitor_id) {
            return false;
        }
        let Some(slot) = self.progress_slot_mut(monitor_id) else {
            return false;
        };
        if !slot.state.is_settled() || slot.outcome_notified {
            return false;
        }
        slot.outcome_notified = true;
        true
    }

    pub fn progress_monitor_status(&self, pane_id: NodeId) -> ProgressMonitorStatus {
        ProgressMonitorStatus {
            pane_id,
            progress_monitors: self.progress_reports(),
        }
    }

    pub(crate) fn progress_monitor_snapshots(
        &self,
        pane_id: NodeId,
    ) -> Vec<crate::persistence::PersistedProgressMonitor> {
        self.progress_monitors
            .iter()
            .map(|slot| crate::persistence::PersistedProgressMonitor {
                pane_id,
                command: slot.state.command.clone(),
                interval_seconds: slot.state.interval.as_secs(),
                latest_progress: slot.state.latest_progress.clone(),
                result_delivery: slot.state.result_delivery.into(),
            })
            .collect()
    }

    /// Applies crash-recovery delivery evidence. Only a caller that separately
    /// checks `Queued` may retry it; attempted/uncertain states remain sticky
    /// evidence.
    pub(crate) fn restore_progress_delivery_state(
        &mut self,
        monitor_id: u64,
        result_delivery: crate::persistence::PersistedProgressDeliveryState,
    ) -> Result<(), String> {
        let slot = self
            .progress_slot_mut(monitor_id)
            .ok_or_else(|| format!("progress monitor {monitor_id} is not installed"))?;
        slot.state.result_delivery = result_delivery.into();
        Ok(())
    }

    /// Stops and removes one monitor, ending its held waits as cleared.
    /// Returns whether it was registered.
    pub fn cancel_progress_monitor(&mut self, monitor_id: u64) -> bool {
        let Some(index) = self
            .progress_monitors
            .iter()
            .position(|slot| slot.state.monitor_id == monitor_id)
        else {
            return false;
        };
        let mut slot = self.progress_monitors.remove(index);
        slot.stop_tasks();
        slot.fence.deactivate();
        self.end_progress_waiters(
            |waited_monitor_id| waited_monitor_id == monitor_id,
            ilium_ipc::ProgressWaitEnd::Cleared,
        );
        true
    }

    /// Stops and removes every monitor of this pane. Used by an unfenced
    /// clear, pane close, and the server's own progress-monitor setting being
    /// disabled mid-run. Returns the removed monitor ids.
    pub fn cancel_progress_monitors(&mut self) -> Vec<u64> {
        let removed: Vec<u64> = self.progress_monitor_ids();
        for mut slot in std::mem::take(&mut self.progress_monitors) {
            slot.stop_tasks();
            slot.fence.deactivate();
        }
        self.end_progress_waiters(|_| true, ilium_ipc::ProgressWaitEnd::Cleared);
        removed
    }

    /// Holds a `wait` request until its monitor settles, is replaced, or is
    /// cleared. Waiters whose client already disconnected are dropped here.
    pub(crate) fn add_progress_waiter(&mut self, waiter: ProgressWaiter) {
        self.progress_waiters
            .retain(|existing| !existing.reply.is_closed());
        self.progress_waiters.push(waiter);
    }

    /// Removes the still-connected waiters for `monitor_id` so the settle
    /// path can hand them the outcome.
    pub(crate) fn take_progress_waiters(&mut self, monitor_id: u64) -> Vec<ProgressWaiter> {
        let (taken, kept) = std::mem::take(&mut self.progress_waiters)
            .into_iter()
            .partition(|waiter| waiter.monitor_id == monitor_id);
        self.progress_waiters = kept;
        taken
            .into_iter()
            .filter(|waiter: &ProgressWaiter| !waiter.reply.is_closed())
            .collect()
    }

    fn end_progress_waiters(
        &mut self,
        is_ended: impl Fn(u64) -> bool,
        end: ilium_ipc::ProgressWaitEnd,
    ) {
        let (ended, kept) = std::mem::take(&mut self.progress_waiters)
            .into_iter()
            .partition(|waiter: &ProgressWaiter| is_ended(waiter.monitor_id));
        self.progress_waiters = kept;
        for waiter in ended {
            // A full or closed reply channel means the waiter is gone or
            // stalled; its CLI falls back to its periodic status check.
            waiter
                .reply
                .try_send(ilium_ipc::ServerEvent::ProgressWaitCompleted {
                    request_id: waiter.request_id,
                    pane_id: waiter.pane_id,
                    result: Ok(ilium_ipc::ProgressWaitOutcome {
                        monitor_id: waiter.monitor_id,
                        end,
                        progress: None,
                        composer_notice_suppressed: false,
                    }),
                });
        }
    }

    /// Cancels this pane's background forwarder task. Called when the pane
    /// is closed; does not touch `session` itself (killing the child
    /// process is the caller's separate responsibility via
    /// `session.kill()`, since a pane can also be torn down after its
    /// child already exited on its own).
    pub fn abort_background_tasks(&mut self) {
        self.detection_effects = None;
        if let Some(forward_task) = self.forward_task.take() {
            forward_task.abort();
        }
        self.cancel_initial_prompt_delivery();
        if let Some(task) = self.close_on_exit_task.take() {
            task.abort();
        }
        self.cancel_auto_answer_task();
        self.cancel_progress_monitors();
        if let Some(task) = self.antigravity_statusline_delivery_task.take() {
            task.abort();
        }
    }
}

/// One held `WaitPaneProgressMonitor` request.
pub(crate) struct ProgressWaiter {
    pub(crate) pane_id: NodeId,
    pub(crate) monitor_id: u64,
    pub(crate) request_id: u64,
    pub(crate) reply: crate::ipc::DirectEventSender,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAgentExit {
    pub generation: u64,
    pub process: AgentProcessKey,
    pub outcome: AgentExitOutcome,
    pub signal_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTranscriptEpoch {
    pub token: String,
    pub generation: u64,
    pub process: AgentProcessKey,
    pub session_id: String,
}

/// Start times are derived from a boot time that the kernel can report one
/// second apart across reads, so a one-second difference is the same process.
/// A replacement differs in class, PID or by more than one second.
fn is_same_agent_process(current: &AgentProcessKey, next: &AgentProcessKey) -> bool {
    current.class == next.class
        && current.process_id == next.process_id
        && current
            .started_at_unix_seconds
            .abs_diff(next.started_at_unix_seconds)
            <= 1
}

fn is_launcher_handoff(current: &AgentProcessKey, next: &AgentProcessKey) -> bool {
    current.class == next.class
        && current.process_id != next.process_id
        && current
            .started_at_unix_seconds
            .abs_diff(next.started_at_unix_seconds)
            <= 1
}

pub(crate) fn agent_process_key(identity: &ilium_detect::AgentIdentity) -> AgentProcessKey {
    AgentProcessKey {
        class: identity.class.clone(),
        process_id: identity.pid,
        started_at_unix_seconds: identity.started_at_unix_seconds,
    }
}

/// Identity boundary for a server-retained goal signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedGoalOwner {
    pub process_id: u32,
    pub process_started_at_unix_seconds: u64,
    pub agent_class: AgentClass,
    pub goal_state: ilium_core::GoalState,
    /// The provider-owned row that last confirmed this phase. An inconclusive
    /// redraw retains this exact evidence only for the same process.
    pub evidence_line: Option<String>,
    pub evidence_rule: Option<ilium_detect::GoalEvidenceRule>,
    pub evidence_pattern: Option<&'static str>,
}

/// Returns the exact provider rule that invalidates a persisted identity.
/// Unknown/custom agents are accepted only when every built-in provider
/// reports the same rule, preserving the existing fail-closed consensus.
pub fn agent_session_identity_transition_rule(
    agent_class: Option<&AgentClass>,
    submitted_line: &str,
) -> Option<SessionIdentityTransitionRule> {
    if let Some(provider) = agent_class.and_then(AgentClass::provider) {
        return provider.session_identity_transition_rule(submitted_line);
    }

    let shared_rule =
        BuiltinAgentProvider::ALL[0].session_identity_transition_rule(submitted_line)?;
    BuiltinAgentProvider::ALL
        .into_iter()
        .all(|provider| {
            provider.session_identity_transition_rule(submitted_line) == Some(shared_rule)
        })
        .then_some(shared_rule)
}

/// Returns true only for the shared interactive command that starts a fresh
/// visible conversation without necessarily replacing the agent process or
/// its externally discoverable session identity.
pub fn clears_agent_conversation(submitted_line: &str) -> bool {
    submitted_line.trim() == "/clear"
}

/// Returns true only for the explicit command that removes a persistent goal.
/// Other `/goal` commands edit, pause, or resume the same attached goal and
/// must not clear the sidebar signal while their footer is temporarily hidden.
pub fn clears_agent_goal(submitted_line: &str) -> bool {
    submitted_line.split_whitespace().eq(["/goal", "clear"])
}

impl Drop for TerminalPaneRuntime {
    /// Belt-and-braces guard against leaked tasks: dropping a `JoinHandle`
    /// on its own does *not* cancel the underlying tokio task (it merely
    /// detaches it), so if some future close/teardown path ever forgot to
    /// call `abort_background_tasks` before letting this value go out of
    /// scope, `forward_task` would keep running -- and keep whatever it
    /// captured (the pty's output receiver, the broadcast sender) alive --
    /// for the rest of the process's life, and a still-pending
    /// `initial_prompt_task` would eventually fire and write its one-shot
    /// prompt into whatever pty session has since reused this pane's slot.
    /// Both aborts are idempotent, so this is a no-op on the normal path
    /// where the caller already aborted them explicitly.
    fn drop(&mut self) {
        self.abort_background_tasks();
    }
}

/// This pane's adaptive poll schedule, owned alongside it so the detection
/// loop (`crate::detection`) can read/update it under the same pane
/// registry lock it already needs to read `session.screen_text()` from --
/// no second lock, no risk of the schedule and the session state it
/// describes drifting out of sync under concurrent access.
pub struct DetectionSchedule {
    pub next_due: Instant,
    /// When this pane's process was started. Lets the detection loop poll a
    /// just-launched command pane quickly until the agent it runs shows up
    /// (see `crate::detection::is_awaiting_launched_agent`).
    pub launched_at: Instant,
    pub current_interval: Duration,
    /// Whether the attached client currently has this pane as its active
    /// view (`ilium_ipc::ClientRequest::SetPaneFocus`). While true,
    /// `crate::detection::interval_for` pins this pane to the loop's own
    /// the focused fast tier regardless of its classified status, since a
    /// pane the user is actually looking at should never lag behind the
    /// coarser working/idle tiers.
    pub client_focused: bool,
    /// Start of the current `crate::detection::force_check` debounce window.
    /// Repeated requests inside it are coalesced at the window boundary.
    pub last_forced: Option<Instant>,
    /// Increments for every user-triggered recheck request, including requests
    /// coalesced by the debounce window. A detection pass captures this value
    /// and cannot overwrite a newer request with its stale deadline/status.
    pub request_generation: u64,
    /// Set by the detection loop while this pane holds an agent that is not
    /// mid-turn and is not focused, i.e. while it sits in the slow idle tier.
    /// Only then does PTY output wake the pane early (see
    /// `crate::detection::wake_for_output`).
    pub wake_on_output: bool,
    /// Start of the current output-wake spacing window.
    pub last_output_wake: Option<Instant>,
    /// Process identity result associated with one refreshed `System` table.
    pub identity_system_generation: Option<u64>,
    pub cached_identity: Option<ilium_detect::AgentIdentity>,
    pub(crate) cached_screen_classification: Option<crate::detection::ScreenClassificationCache>,
}

/// What a pane resource should be built from -- either a terminal to spawn
/// per [`TerminalOrigin`], or an editor pointing at a (possibly
/// not-yet-chosen) path. Shared by the crash-recovery snapshot schema
/// (`crate::persistence::PaneSnapshot`, which needs exactly this to record
/// what to respawn) and by `crate::ipc::handlers::spawn_and_register_pane`
/// (which needs exactly this to actually do the respawning for both a
/// client-initiated `NewPane` and startup crash-recovery restoration), so it
/// lives here, next to the `TerminalOrigin` it wraps, rather than being
/// defined once per caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneSnapshotKind {
    Terminal(TerminalOrigin),
    Editor { path: Option<PathBuf> },
}

/// One entry in the server's pane registry: either a live terminal or an
/// editor pane's known file path.
pub enum PaneResource {
    Terminal(Box<TerminalPaneRuntime>),
    /// `None` means the editor pane was created with no file chosen yet.
    Editor {
        path: Option<PathBuf>,
    },
    /// A restored pane that has no live process yet: its restore is queued,
    /// or starting it failed and a retry is pending. The original snapshot
    /// kind is kept so a failed start never drops the pane from the tree or
    /// from the next snapshot.
    Unrestored(Box<UnrestoredPane>),
}

/// Everything needed to start a snapshot pane later, exactly as saved.
#[derive(Debug, Clone)]
pub struct UnrestoredPane {
    /// The saved kind, persisted unchanged while the pane stays unrestored.
    pub kind: PaneSnapshotKind,
    /// The saved progress monitors, re-registered once the pane starts.
    pub(crate) progress_monitors: Vec<crate::persistence::PersistedProgressMonitor>,
    /// Why the last start failed; `None` while the first attempt is queued.
    pub failure: Option<String>,
    /// Failed start attempts so far.
    pub attempts: u32,
    /// Latest size a client asked for, applied once the pane starts.
    pub size: Option<(u16, u16)>,
}

impl UnrestoredPane {
    pub fn queued(kind: PaneSnapshotKind) -> Self {
        Self {
            kind,
            progress_monitors: Vec::new(),
            failure: None,
            attempts: 0,
            size: None,
        }
    }

    /// The message shown when input reaches a pane that has no process.
    pub fn unavailable_message(&self, pane_id: NodeId) -> String {
        match &self.failure {
            Some(failure) => format!(
                "pane {pane_id:?} is not running yet: starting it failed ({failure}); \
                 ilium retries automatically"
            ),
            None => format!("pane {pane_id:?} is still being restored"),
        }
    }
}

impl PaneResource {
    /// Cancels any background tasks this resource owns. A no-op for
    /// `Editor` and `Unrestored` (they own none). Called on
    /// `ClosePane`/session teardown before the resource is dropped.
    pub fn abort_background_tasks(&mut self) {
        if let PaneResource::Terminal(runtime) = self {
            runtime.abort_background_tasks();
        }
    }
}

/// Spawns the pty for a new terminal pane per `origin`, at the default
/// starting size (see [`DEFAULT_PANE_ROWS`]/[`DEFAULT_PANE_COLS`]), rooted
/// at `cwd`. Synchronous and does not touch tokio -- the caller is
/// responsible for spawning the async forwarder task around the returned
/// session's `subscribe_output_bytes()` receiver.
pub struct SpawnedTerminalSession {
    pub session: PtySession,
    /// Known before launch only for a fresh exact `claude` command, where
    /// ilium supplies Claude Code's supported `--session-id` UUID itself.
    pub session_id: Option<String>,
}

struct TerminalLaunchPlan {
    command_line: Option<String>,
    session_id: Option<String>,
}

/// The UUID in an ilium-generated `claude --session-id <uuid>` command, the
/// form a snapshot keeps for a fresh Claude pane whose transcript detection
/// had not confirmed yet.
pub(crate) fn generated_claude_session_id(command_line: &str) -> Option<&str> {
    let session_id = command_line.strip_prefix("claude --session-id ")?;
    uuid::Uuid::parse_str(session_id).ok()?;
    Some(session_id)
}

/// Builds the shell command and any identity ilium can know before spawn.
/// Exact fresh Claude launches receive a UUID through Claude's supported
/// `--session-id` flag; all other commands remain byte-for-byte user-owned.
/// A restored `claude --session-id <uuid>` resumes that conversation when
/// its transcript exists (Claude refuses to reuse an existing id) and keeps
/// the same id otherwise, so the conversation is never lost either way.
fn terminal_launch_plan(
    origin: &TerminalOrigin,
    claude_transcript_exists: impl FnOnce(&str) -> bool,
) -> TerminalLaunchPlan {
    if let TerminalOrigin::CustomAgent {
        command_line,
        frozen,
        ..
    } = origin
    {
        return if *frozen {
            TerminalLaunchPlan {
                command_line: None,
                session_id: None,
            }
        } else {
            terminal_launch_plan(
                &TerminalOrigin::Command(command_line.clone()),
                claude_transcript_exists,
            )
        };
    }
    if let TerminalOrigin::Command(command_line) = origin {
        if let Some(session_id) = generated_claude_session_id(command_line) {
            return if claude_transcript_exists(session_id) {
                TerminalLaunchPlan {
                    command_line: Some(format!("claude --resume {session_id}")),
                    session_id: None,
                }
            } else {
                TerminalLaunchPlan {
                    command_line: Some(command_line.clone()),
                    session_id: Some(session_id.to_string()),
                }
            };
        }
    }
    match origin {
        TerminalOrigin::PlainShell => TerminalLaunchPlan {
            command_line: None,
            session_id: None,
        },
        TerminalOrigin::Frozen { .. } => TerminalLaunchPlan {
            command_line: None,
            session_id: None,
        },
        TerminalOrigin::Command(command_line) if command_line == "claude" => {
            // Unquoted deliberately: this command line is later fed whole to
            // `$SHELL -c` on Unix but to `cmd.exe /C` on Windows (see
            // `shell_command`), and single quotes are not a quote character
            // to `cmd.exe` -- they would reach `claude` as literal characters
            // in the id. A v4 UUID is only hex digits and hyphens, so it
            // never needs quoting on either shell.
            let session_id = uuid::Uuid::new_v4().to_string();
            TerminalLaunchPlan {
                command_line: Some(format!("claude --session-id {session_id}")),
                session_id: Some(session_id),
            }
        }
        TerminalOrigin::Command(command_line) => TerminalLaunchPlan {
            command_line: Some(command_line.clone()),
            session_id: None,
        },
        TerminalOrigin::CustomAgent { .. } => unreachable!("custom origins are handled above"),
    }
}

/// The interactive shell a pane runs, and the flag that makes it execute one
/// command line and exit.
///
/// `$SHELL` is the user's own choice wherever it is set, which on Unix is
/// essentially always. It is normally unset on Windows, and the Unix fallback
/// is not merely unhelpful there but fatal: `/bin/sh` does not exist, so every
/// pane spawn fails outright. Windows falls back to `%COMSPEC%`, and its
/// command flag is `/C` rather than `-c`.
fn shell_command() -> (String, &'static str) {
    if cfg!(windows) {
        let shell = std::env::var("SHELL")
            .or_else(|_| std::env::var("COMSPEC"))
            .unwrap_or_else(|_| "cmd.exe".to_string());
        // A `SHELL` pointing at a POSIX shell (Git Bash, MSYS) still takes
        // `-c`; only the `cmd.exe` family uses `/C`. Decide from the
        // executable's file stem, not the whole path -- a POSIX shell that
        // merely lives under a directory containing "cmd" (e.g.
        // `C:\cmder\...\bash.exe`) must still get `-c`.
        let is_cmd_family = Path::new(&shell)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("cmd"));
        let flag = if is_cmd_family { "/C" } else { "-c" };
        (shell, flag)
    } else {
        (
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
            "-c",
        )
    }
}

/// Carries a pane command line to `cmd.exe /C` without a second quoting layer.
const CMD_COMMAND_LINE_ENV: &str = "ILIUM_PANE_COMMAND_LINE";

/// The shell arguments (and any environment entry) that run `command_line`.
///
/// The PTY layer quotes each argument for the Microsoft C runtime, escaping
/// inner `"` as `\"`. `cmd.exe` does not understand that escape, so a command
/// line holding any quoted word (every argument with a space, as `ilium
/// new-pane` renders them) reached `cmd.exe /C` mangled and failed. `cmd.exe`
/// expands `%VAR%` before it parses quotes and redirections, so passing the
/// line through the environment runs it exactly as written. The line is not
/// expanded a second time, so a literal `%` in it stays literal.
fn shell_invocation(
    command_flag: &'static str,
    command_line: String,
) -> (Vec<String>, Option<(&'static str, String)>) {
    if command_flag == "/C" {
        (
            vec![
                command_flag.to_string(),
                format!("%{CMD_COMMAND_LINE_ENV}%"),
            ],
            Some((CMD_COMMAND_LINE_ENV, command_line)),
        )
    } else {
        (vec![command_flag.to_string(), command_line], None)
    }
}

/// This session's identity, injected as environment variables into every
/// spawned terminal pane so a process running inside it -- e.g. the `ilium
/// progress set` CLI subcommand -- can address this exact pane on this exact
/// server without the caller needing to already know the session's
/// runtime-directory layout. No existing feature needed a pane to identify
/// itself this way (the file-backed chatroom feature is project-scoped, not
/// pane-scoped, and deliberately avoids the server entirely).
pub struct PaneIdentityEnv<'a> {
    pub pane_id: NodeId,
    pub session_name: &'a str,
    pub socket_path: &'a Path,
    pub worktree_root: Option<&'a Path>,
}

/// Spawn with validated profile variables as structured process environment.
/// Values never enter the shell command or the durable terminal origin.
pub(crate) fn spawn_terminal_session_with_environment(
    origin: &TerminalOrigin,
    cwd: &Path,
    identity: &PaneIdentityEnv<'_>,
    quota: &ilium_execution::QuotaGroup,
    custom_launch: Option<&ilium_core::custom_agent::ResolvedCustomAgentLaunch>,
) -> Result<SpawnedTerminalSession, PtyError> {
    let (shell, command_flag) = shell_command();
    let launch_plan = terminal_launch_plan(origin, |session_id| {
        directories::BaseDirs::new().is_some_and(|base| {
            ilium_agent_session::claude_transcript_path(base.home_dir(), cwd, session_id).is_file()
        })
    });
    // A profile may swap the program word and add arguments; the plan's session
    // identity is unaffected because only the leading word is rewritten.
    let command_line = match (launch_plan.command_line, custom_launch) {
        (Some(line), Some(launch)) => Some(launch.customize_command_line(&line)),
        (line, _) => line,
    };
    let environment = custom_launch.map_or(&[][..], |launch| launch.environment.as_slice());
    let command = match command_line {
        None => PtyCommand::new(shell, cwd, DEFAULT_PANE_ROWS, DEFAULT_PANE_COLS),
        Some(command_line) => {
            let (args, carried) = shell_invocation(command_flag, command_line);
            let command = args.into_iter().fold(
                PtyCommand::new(shell, cwd, DEFAULT_PANE_ROWS, DEFAULT_PANE_COLS),
                |command, arg| command.arg(arg),
            );
            match carried {
                Some((key, value)) => command.env(key, value),
                None => command,
            }
        }
    };
    let command = environment.iter().fold(command, |command, entry| {
        command.env(&entry.key, &entry.value)
    });
    let mut command = command
        .env(ilium_ipc::pane_env::PANE_ID, identity.pane_id.0.to_string())
        .env(ilium_ipc::pane_env::SESSION_NAME, identity.session_name)
        .env(
            ilium_ipc::pane_env::SESSION_SOCKET,
            identity.socket_path.to_string_lossy().into_owned(),
        );
    if let Some(worktree_root) = identity.worktree_root {
        command = command.env(
            ilium_ipc::pane_env::WORKTREE,
            worktree_root.to_string_lossy().into_owned(),
        );
    }
    Ok(SpawnedTerminalSession {
        session: PtySession::spawn_with_quota(command, quota.clone())?,
        session_id: launch_plan.session_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_command_lines_travel_through_the_environment_verbatim() {
        let line = r#"C:\Windows\system32\cmd.exe /d /q /k "echo 1>pane-marker.txt""#.to_string();
        let (args, carried) = shell_invocation("/C", line.clone());
        assert_eq!(args, ["/C", "%ILIUM_PANE_COMMAND_LINE%"]);
        // The argument has no space or quote, so no C-runtime quoting touches it.
        assert!(!args[1].contains([' ', '"']));
        assert_eq!(carried, Some((CMD_COMMAND_LINE_ENV, line.clone())));
        let (args, carried) = shell_invocation("-c", line.clone());
        assert_eq!(args, ["-c".to_string(), line]);
        assert_eq!(carried, None);
    }

    #[cfg(unix)]
    #[test]
    fn unknown_native_observation_cannot_authorize_automatic_agent_input() {
        let directory = tempfile::tempdir().expect("isolated directory");
        let session = ilium_pty::PtySession::spawn(
            ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                .arg("-c")
                .arg("exec cat"),
        )
        .expect("fixture PTY");
        let mut runtime = TerminalPaneRuntime::new(
            session,
            TerminalOrigin::PlainShell,
            None,
            Duration::from_secs(1),
        );
        assert!(runtime.cache_wait_source().is_none());
        let identity = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 123,
            started_at_unix_seconds: 456,
            process_name: "codex".to_owned(),
            matched_signature: "codex".to_owned(),
            process_tree_depth: 1,
        };
        runtime.agent_process_key = Some(agent_process_key(&identity));
        // Process classification without a verified session and transcript is
        // insufficient to authorize cache-wait evidence.
        assert!(runtime.cache_wait_source().is_none());
        runtime.detection_schedule.cached_identity = Some(identity);
        runtime.agent_input_available = true;
        let status =
            PaneStatus::from_activity(AgentClass::Codex, ilium_core::AgentActivity::Working, None);
        assert!(runtime
            .automated_agent_input_rejection(&status, None)
            .is_some());
        runtime.origin = TerminalOrigin::Command("codex".to_owned());
        assert!(runtime
            .automated_agent_input_rejection(&status, None)
            .is_some());
        runtime.session.kill().expect("close fixture");
    }

    #[cfg(unix)]
    #[test]
    fn a_start_time_that_drifts_by_one_second_keeps_the_same_agent_process() {
        let directory = tempfile::tempdir().expect("isolated directory");
        let session = ilium_pty::PtySession::spawn(
            ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                .arg("-c")
                .arg("exec cat"),
        )
        .expect("fixture PTY");
        let mut runtime = TerminalPaneRuntime::new(
            session,
            TerminalOrigin::PlainShell,
            None,
            Duration::from_secs(1),
        );
        let mut identity = ilium_detect::AgentIdentity {
            class: AgentClass::Claude,
            pid: 123,
            started_at_unix_seconds: 456,
            process_name: "claude".to_owned(),
            matched_signature: "claude".to_owned(),
            process_tree_depth: 1,
        };
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(false));
        runtime.is_session_identity_invalidated = true;
        runtime.invalidated_session_id = Some("old".to_owned());
        // The boot time the process table derives start times from can move
        // by a second between reads; that is the same process, not a new one.
        identity.started_at_unix_seconds += 1;
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(false));
        assert!(runtime.is_session_identity_invalidated);
        assert_eq!(runtime.invalidated_session_id.as_deref(), Some("old"));
        identity.started_at_unix_seconds += 5;
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(true));
        assert!(!runtime.is_session_identity_invalidated);
        runtime.session.kill().expect("close fixture");
    }

    #[cfg(unix)]
    #[test]
    fn a_launcher_handing_off_to_its_agent_keeps_the_session_quarantine() {
        let directory = tempfile::tempdir().expect("isolated directory");
        let session = ilium_pty::PtySession::spawn(
            ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                .arg("-c")
                .arg("exec cat"),
        )
        .expect("fixture PTY");
        let mut runtime = TerminalPaneRuntime::new(
            session,
            TerminalOrigin::PlainShell,
            None,
            Duration::from_secs(1),
        );
        let mut identity = ilium_detect::AgentIdentity {
            class: AgentClass::Claude,
            pid: 123,
            started_at_unix_seconds: 456,
            process_name: "claude".to_owned(),
            matched_signature: "claude".to_owned(),
            process_tree_depth: 1,
        };
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(false));
        runtime.session_process_id = Some(123);
        runtime.is_session_identity_invalidated = true;
        runtime.invalidated_session_id = Some("old".to_owned());
        identity.pid = 124;
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(false));
        assert!(runtime.is_session_identity_invalidated);
        assert_eq!(runtime.invalidated_session_id.as_deref(), Some("old"));
        assert_eq!(runtime.session_process_id, Some(124));
        identity.started_at_unix_seconds += 5;
        identity.pid = 125;
        assert_eq!(runtime.adopt_agent_process(&identity), Ok(true));
        assert!(!runtime.is_session_identity_invalidated);
        runtime.session.kill().expect("close fixture");
    }

    #[test]
    fn custom_claude_uses_the_same_session_id_launch_as_the_base_provider() {
        let origin = TerminalOrigin::CustomAgent {
            identity: ilium_core::custom_agent::CustomAgentIdentity {
                profile_id: "work".into(),
                base_provider: BuiltinAgentProvider::Claude,
            },
            command_line: "claude".into(),
            frozen: false,
        };
        let plan = terminal_launch_plan(&origin, |_| false);
        let session_id = plan.session_id.unwrap();
        assert!(uuid::Uuid::parse_str(&session_id).is_ok());
        assert_eq!(
            plan.command_line,
            Some(format!("claude --session-id {session_id}"))
        );
    }

    #[test]
    fn exact_fresh_claude_launch_gets_a_matching_uuid_argument() {
        let plan = terminal_launch_plan(&TerminalOrigin::Command("claude".to_string()), |_| false);
        let session_id = plan.session_id.expect("generated session id");

        assert!(uuid::Uuid::parse_str(&session_id).is_ok());
        assert_eq!(
            plan.command_line,
            Some(format!("claude --session-id {session_id}"))
        );
    }

    #[test]
    fn restored_generated_claude_id_resumes_only_when_its_transcript_exists() {
        let session_id = "0b0c3a52-6a5e-4c1f-9d55-2a8e9f1b7c10";
        let origin = TerminalOrigin::Command(format!("claude --session-id {session_id}"));

        let resumed = terminal_launch_plan(&origin, |id| id == session_id);
        assert_eq!(
            resumed.command_line,
            Some(format!("claude --resume {session_id}"))
        );
        assert_eq!(resumed.session_id, None);

        let fresh = terminal_launch_plan(&origin, |_| false);
        assert_eq!(
            fresh.command_line,
            Some(format!("claude --session-id {session_id}"))
        );
        assert_eq!(fresh.session_id.as_deref(), Some(session_id));
    }

    #[test]
    fn non_exact_commands_are_not_rewritten() {
        for command_line in ["codex", "claude --dangerously-skip-permissions"] {
            let plan =
                terminal_launch_plan(&TerminalOrigin::Command(command_line.to_string()), |_| {
                    false
                });
            assert_eq!(plan.command_line.as_deref(), Some(command_line));
            assert_eq!(plan.session_id, None);
        }
    }

    #[test]
    fn provider_specific_and_consensus_session_transitions_invalidate_identity() {
        for command in ["/resume", "/resume abc", "/branch release", "/new"] {
            assert!(
                agent_session_identity_transition_rule(Some(&AgentClass::Claude), command)
                    .is_some()
            );
            assert!(agent_session_identity_transition_rule(None, command).is_some());
        }
        for input in ["please run /resume", "/fork investigate", "resume"] {
            assert!(
                agent_session_identity_transition_rule(Some(&AgentClass::Codex), input).is_none()
            );
        }
        assert!(
            agent_session_identity_transition_rule(Some(&AgentClass::Codex), "/clear").is_some()
        );
        assert_eq!(
            agent_session_identity_transition_rule(Some(&AgentClass::Codex), "/clear"),
            Some(SessionIdentityTransitionRule::ClaudeOrCodexClearStartsFreshSession)
        );
        assert_eq!(
            agent_session_identity_transition_rule(Some(&AgentClass::Claude), "/clear"),
            Some(SessionIdentityTransitionRule::ClaudeOrCodexClearStartsFreshSession)
        );
        assert_eq!(
            agent_session_identity_transition_rule(None, "/resume another"),
            Some(SessionIdentityTransitionRule::SharedNewSessionCommand)
        );
        assert!(agent_session_identity_transition_rule(None, "/clear").is_none());
    }

    #[test]
    fn only_the_exact_clear_command_resets_visible_agent_history() {
        assert!(clears_agent_conversation("/clear"));
        assert!(clears_agent_conversation("  /clear  "));
        for command in ["/clear later", "please /clear", "/clearance", "/new"] {
            assert!(!clears_agent_conversation(command));
        }
    }

    #[test]
    fn only_the_exact_goal_clear_command_removes_confirmed_goal_ownership() {
        assert!(clears_agent_goal("/goal clear"));
        assert!(clears_agent_goal("  /goal   clear  "));
        for command in [
            "/goal",
            "/goal pause",
            "/goal resume",
            "/goal clear later",
            "please /goal clear",
        ] {
            assert!(!clears_agent_goal(command));
        }
    }

    #[test]
    fn cleared_standard_resume_titles_drop_the_stale_id() {
        assert_eq!(
            TerminalOrigin::Command(
                "claude --resume '11111111-1111-4111-8111-111111111111'".to_string()
            )
            .pane_name_without_stale_session(),
            "claude"
        );
        assert_eq!(
            TerminalOrigin::Command(
                "codex resume '11111111-1111-4111-8111-111111111111'".to_string()
            )
            .pane_name_without_stale_session(),
            "codex"
        );
        // Regression test: Antigravity is a full `BuiltinAgentProvider::ALL`
        // registry entry alongside Claude and Codex, so its persisted resume
        // command must drop its stale ID exactly like the other two instead
        // of falling through to the raw, still-stale command line.
        assert_eq!(
            TerminalOrigin::Command(
                "agy --conversation '11111111-1111-4111-8111-111111111111'".to_string()
            )
            .pane_name_without_stale_session(),
            "agy"
        );
        assert_eq!(
            TerminalOrigin::Command("custom resume value".to_string())
                .pane_name_without_stale_session(),
            "custom resume value"
        );
    }
}
