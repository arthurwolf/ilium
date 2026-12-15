//! Wire types shared by `ilium-client` and `ilium-server`. Nothing in
//! this module does I/O -- it's message shapes only, framed onto a stream
//! by [`crate::framing`]. Tree-structural types (`NodeId`,
//! `TreeMoveDirection`, `PaneStatus`) are used directly from `ilium-core`
//! rather than redefined here, so the client and server always agree on
//! what a "move" or a "pane status" means; this crate never invents a
//! second copy of a domain concept ilium-core already owns.

use std::path::PathBuf;

use ilium_agent_debug::{AgentDebugEntry, AgentDebugEventDraft, PaneResizeCause};
use ilium_core::{
    AgentClass, BoardStorage, BuiltinAgentProvider, NodeActivityRevision, NodeId, PaneProgress,
    PaneStatus, PaneTitleSource, ProgressTaskReport, PromptQueueDelivery, RestructurePlan,
    SplitOrientation, Tree, TreeMoveDirection,
};
use ilium_sound::{SoundSettings, SoundSourceKind};
use serde::{Deserialize, Serialize};

/// Presentation and conversation captured before an AI title proposal begins.
/// Eligibility is deliberately absent: the server establishes it from its own
/// receipt-backed task evidence or a project-verified transcript. Activity
/// revisions remain separate because ordinary output does not change a title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTitleObservation {
    pub pane_id: NodeId,
    pub presentation_revision: u64,
    pub agent_class: Option<AgentClass>,
    pub session_id: Option<String>,
    pub process_id: Option<u32>,
    pub title_generation: u64,
}

/// Live server-owned settings that control agent identification and polling.
/// A zero `*_poll_seconds` value is the explicit wire sentinel for the
/// detector's effective 500 ms minimum, preserving a configured zero across
/// attach, edits, and persistence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDetectionSettings {
    pub working_poll_seconds: u64,
    pub idle_poll_seconds: u64,
    pub custom_signatures: Vec<CustomAgentSignature>,
}

/// A connection-scoped request to observe one regular expression against the
/// currently visible terminal grid. IDs are meaningful only with a revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusScreenWatch {
    pub id: u16,
    pub pattern: ilium_core::status_rule_expression::ScreenPattern,
}

/// A pane's observation for one watch revision. Unknown is distinct from a
/// negative match, so negated conditions cannot fire on unavailable screens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusScreenObservation {
    pub pane_id: NodeId,
    pub revision: u64,
    pub screen_generation: u64,
    pub matched: Vec<u16>,
    pub unknown: Vec<u16>,
}

/// The server refused a whole `SetStatusScreenWatches` revision. Every watch
/// of that revision stays `Unknown` (never a negative match) on the client;
/// `watch_id` names the offending watch when the refusal is about one watch
/// (invalid pattern, pattern length, duplicate identifier) and is `None` for
/// set-wide limits such as the watch count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusScreenWatchRejection {
    pub revision: u64,
    pub watch_id: Option<u16>,
    pub message: String,
}

/// One process-name substring and the agent class assigned when it matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomAgentSignature {
    pub name_substring: String,
    pub class: AgentClass,
}

/// A rejected live settings update, returned without changing the accepted
/// server configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDetectionSettingsError {
    pub message: String,
}

/// What kind of pane to create for a [`ClientRequest::NewPane`]. Kept
/// separate from `ilium_core::PaneContentKind`/`PaneStatus` because those
/// describe a pane's *current* content/state in the tree, while this
/// describes what the *server* should spawn -- e.g. `Command` carries the
/// shell command line to launch, which has no equivalent in the domain
/// model (the tree only ever records that a pane is a `Terminal`, not what
/// was run in it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NewPaneKind {
    /// Spawn the user's default shell.
    PlainShell,
    /// Spawn a specific command line (e.g. `claude`, `codex`) instead of
    /// the default shell.
    Command(String),
    /// Open a file in the built-in editor pane.
    Editor(PathBuf),
    /// Spawn `command_line`, write `initial_input` into its PTY, then submit
    /// it with Enter. Appended so existing bincode variant indexes remain
    /// stable for clients and detached servers built from an earlier source.
    CommandWithInitialInput {
        command_line: String,
        initial_input: String,
    },
    /// Spawn a specific command line like [`NewPaneKind::Command`], and have
    /// the server close the pane (after a short minimum lifetime) once the
    /// command has exited. Used by `ilium new-pane` unless `--keep-open` is
    /// given. Appended so existing bincode variant indexes remain stable.
    CommandClosingOnExit(String),
    /// Resolve the profile server-side at launch. Only non-secret identity and
    /// optional initial input cross the wire; environment values stay in the
    /// private configuration and in the spawned process environment.
    CustomAgent {
        identity: ilium_core::custom_agent::CustomAgentIdentity,
        initial_input: Option<String>,
    },
}

/// Server-side starting-directory strategy for a newly spawned terminal.
/// The client chooses the policy from its persisted settings, while the
/// server resolves live process cwd information it alone owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NewPaneWorkingDirectory {
    ProjectRoot,
    FocusedTerminal,
    LastUsed,
    /// Resolve the recorded launch directory of this workspace pane on the
    /// server, so a context-menu action never trusts a client-supplied path.
    WorkspacePane(NodeId),
    /// Start in this exact directory, chosen by a program driving the session
    /// (`ilium ctl new-pane --cwd`, the HTTP API). The server canonicalizes it
    /// and refuses anything that is not an existing directory. Appended so
    /// every earlier bincode variant index stays stable.
    Directory(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseEventKind {
    Down(MouseButton),
    Up(MouseButton),
    Drag(MouseButton),
    Moved,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

/// Modifier keys held during a mouse event. A plain struct of `bool`s
/// rather than a bitflags type -- three fields, always all three
/// meaningful, no need for an extra dependency just to name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MouseModifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}

/// The semantic origin of an Enter submission. Raw terminal bytes are not
/// enough to recover this reliably: bracketed paste may contain newlines,
/// while scheduled and queued prompts bypass the interactive key handler.
/// The server echoes this value only after the complete PTY write succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptSubmissionSource {
    Keyboard,
    VoiceControl,
    ScheduledInput,
    QueuedPrompt,
    InitialAgentPrompt,
    /// A submission written by an agent-toolbar button (e.g. `/compact`,
    /// `/clear`, a model switch) rather than typed or pasted by hand.
    /// Appended last to preserve every earlier variant's bincode
    /// discriminant, matching `ClientRequest`'s own append-only convention.
    ToolbarAction,
    /// The "ask for update" tree action: a fixed status-check prompt sent to
    /// one or more idle/done agent panes. Appended last for the same reason
    /// as `ToolbarAction`.
    AskForUpdate,
    /// A regex Text Trigger response written by the detached server after a
    /// completed eligible terminal-output line matched a configured rule.
    TextTrigger,
    /// A task-terminal or monitor-failure notification emitted by the progress
    /// lifecycle coordinator.
    ProgressResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgressMonitorRejectionCode {
    Disabled,
    InvalidRequest,
    InvalidProbeReport,
    ProbeSpawnFailed,
    ProbeTimedOut,
    ProbeExitedNonZero,
    ProbeOutputTooLarge,
    ProbeIoFailed,
    PaneNotFound,
    StaleMonitor,
    /// The pane already holds the maximum number of monitors.
    TooManyMonitors,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressMonitorRejection {
    pub code: ProgressMonitorRejectionCode,
    pub message: String,
}

/// Successful one-shot validation of a progress command. It intentionally has
/// no monitor ID because `check` does not install persistent state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressMonitorPreflight {
    pub report: ProgressTaskReport,
    pub checked_at_unix_millis: u64,
}

/// Positive acknowledgement that the server committed a new registration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressMonitorAccepted {
    pub monitor_id: u64,
    pub progress: PaneProgress,
}

/// Why a `WaitPaneProgressMonitor` request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgressWaitEnd {
    /// The task reported done/error, or the monitor itself failed.
    Settled,
    /// Sent only by servers that held one monitor per pane, when a newer
    /// `set` replaced the waited monitor. Kept so this variant's index stays
    /// stable on the wire: a new `ilium` command still decodes replies from
    /// an older running server. Current servers report `Cleared` instead.
    Superseded,
    /// The monitor was cleared (explicitly, by `set --replace`, or with its
    /// pane), or monitoring was switched off.
    Cleared,
}

/// Result of one held progress wait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressWaitOutcome {
    pub monitor_id: u64,
    pub end: ProgressWaitEnd,
    /// Final monitor state for `Settled`; `None` otherwise.
    pub progress: Option<PaneProgress>,
    /// `true` when this reply replaces the composer notification. `false`
    /// means a notification was already typed (or may still be), so the agent
    /// should treat it as a duplicate of this reply.
    pub composer_notice_suppressed: bool,
}

/// Correlated machine-readable status returned by `ilium progress status`:
/// every monitor registered on the pane, in registration order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressMonitorStatus {
    pub pane_id: NodeId,
    /// Keeps the former `Option` wire layout for zero or one monitor (see
    /// `ilium_core::option_compatible_list`).
    #[serde(with = "ilium_core::option_compatible_list")]
    pub progress_monitors: Vec<PaneProgress>,
}

/// Version used to decide whether this repository supports safe worktree
/// removal. The server obtains it from Git; clients only display the fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

/// One registered Git worktree in a repository-facts response. Ownership is
/// asserted by the server from a validated Git metadata marker, never by the
/// path or the presence of a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceWorktreeFact {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub created_by_ilium: bool,
    pub is_dirty: bool,
    pub occupied_pane_id: Option<NodeId>,
}

/// Snapshot returned when the create-agent dialog opens. The server checks
/// every choice again when creation begins because Git state may change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFacts {
    pub repo_common_dir: PathBuf,
    pub checkout_root: PathBuf,
    pub project_subpath: PathBuf,
    pub current_branch: Option<String>,
    pub default_base_ref: String,
    pub default_base_commit: String,
    pub local_branches: Vec<String>,
    pub worktrees: Vec<WorkspaceWorktreeFact>,
    /// Dirty entries in the checkout from which this project was queried.
    pub source_dirty_count: u32,
    pub main_dirty_count: u32,
    /// The source checkout has a `.gitmodules` file; new worktrees may need
    /// a setup command before their submodules are ready.
    pub has_gitmodules: bool,
    pub git_version: WorkspaceGitVersion,
}

/// A new branch/worktree, or an already registered worktree to launch in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceClosePolicy {
    #[default]
    Keep,
    OfferRemovalWhenSafe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceCreateSpec {
    New {
        branch: String,
        base_ref: String,
        path: PathBuf,
    },
    Existing {
        path: PathBuf,
    },
    /// An API caller supplies a branch and optional base; the server derives
    /// the sibling checkout path from the repository's main worktree.
    NewAtDefaultPath {
        branch: String,
        base_ref: Option<String>,
    },
    /// A new worktree with a user-configured command to run before the agent
    /// starts. Separate from `New` to retain the existing bincode layout.
    NewWithSetup {
        branch: String,
        base_ref: String,
        path: PathBuf,
        setup_command: String,
    },
    /// A control caller lets the server choose the sibling path while still
    /// sending the initiating client's exact setup setting.
    NewAtDefaultPathWithSetup {
        branch: String,
        base_ref: Option<String>,
        setup_command: String,
    },
    NewWithOptions {
        branch: String,
        base_ref: String,
        path: PathBuf,
        setup_command: String,
        close_policy: WorkspaceClosePolicy,
    },
    ExistingWithOptions {
        path: PathBuf,
        close_policy: WorkspaceClosePolicy,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceCreateStage {
    CreatingWorktree,
    Preparing,
    Starting,
    RunningSetup,
}

/// Live, non-persisted Git facts for a workspace pane. `missing` is true if
/// its directory or Git worktree registration has disappeared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitStatus {
    pub branch: Option<String>,
    pub detached: bool,
    pub ahead: u32,
    pub behind: u32,
    pub staged: u32,
    pub modified: u32,
    pub untracked: u32,
    pub conflicted: u32,
    pub upstream: Option<String>,
    pub last_commit_subject: Option<String>,
    pub checked_at_unix_millis: u64,
    /// Absent after a HEAD-only probe; file counts remain unverified until a
    /// full porcelain status has completed for this worktree.
    pub full_checked_at_unix_millis: Option<u64>,
    pub missing: bool,
}

/// Explicit worktree disposition selected when closing a workspace pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceDisposition {
    Keep,
    RemoveWorktree,
    RemoveWorktreeAndBranch,
}

/// Complete provenance plus the directory generation selected by the inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePruneTarget {
    pub repo_common_dir: PathBuf,
    pub worktree_root: PathBuf,
    pub workspace_id: String,
    pub creation_branch: String,
    pub base_ref: String,
    pub base_commit: String,
    pub created_at_unix: i64,
    pub metadata_directory: PathBuf,
    pub root_device: u64,
    pub root_inode: u64,
    pub metadata_device: u64,
    pub metadata_inode: u64,
    pub expected_head: String,
}
/// File discard is separate from branch deletion and cannot waive identity or custody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePruneMode {
    Safe,
    DiscardFiles { confirmed_path: PathBuf },
}
/// There is intentionally no forced branch deletion variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePruneBranchPolicy {
    Keep,
    DeleteIfSafe,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceInventoryOwner {
    Owned,
    Foreign,
    Unavailable { reason: String },
}
/// All blocker lists are observations, not a promise that a later mutation will succeed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInventoryEntry {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
    pub is_locked: bool,
    pub is_prunable: bool,
    pub owner: WorkspaceInventoryOwner,
    pub target: Option<WorkspacePruneTarget>,
    pub occupied_pane_ids: Vec<NodeId>,
    pub protected_paths: Vec<PathBuf>,
    pub safe_blockers: Vec<String>,
    pub discard_blockers: Vec<String>,
    pub merge_target: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInventory {
    pub repo_common_dir: PathBuf,
    pub control_directory: PathBuf,
    pub total_worktrees: usize,
    pub truncated: bool,
    pub entries: Vec<WorkspaceInventoryEntry>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePruneOutcome {
    Removed,
    Blocked,
    Uncertain,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePruneBranchOutcome {
    /// This operation did not establish deletion; branch existence is not implied.
    Kept,
    Deleted,
    Absent,
    Unknown,
}
/// `None` postconditions mean unavailable/not probed, never false.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePruneResult {
    pub outcome: WorkspacePruneOutcome,
    /// Whether the removal adapter was invoked; acquiring its repository lease may create a lock file.
    pub mutation_attempted: bool, // Record attempted destructive work independently of final observations.
    pub path_present: Option<bool>,
    pub registration_present: Option<bool>,
    pub metadata_present: Option<bool>,
    pub branch_outcome: WorkspacePruneBranchOutcome,
    pub reasons: Vec<String>,
}

/// An explicit Antigravity status-line action. Cancellation is distinct from
/// deletion so a disabled setting can invalidate stale work without writing
/// `/statusline delete` into a live pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AntigravityStatuslineAction {
    SetCommand { command: String },
    DeleteCommand,
    CancelPending,
    DisableCommand,
}

/// Requests sent from `ilium-client` to `ilium-server`. Everything here
/// is either a tree-structural command (delegated straight to
/// `ilium_core::Tree` methods server-side) or a pane-IO command (raw
/// bytes/coordinates the server forwards to the right PTY via
/// `ilium-pty`). Terminal-capability encoding (e.g. which mouse protocol
/// a pane's foreground app negotiated) stays entirely client-side: the
/// client already has to track that per-pane to render correctly, and the
/// server has no business knowing about it, so `KeyInput`/`MouseInput`
/// carry data the server can forward opaquely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientRequest {
    /// Attach this client connection to the named session. `hello` is the plugin handshake
    /// record (reference-host-ipc.md HST-103).
    Attach {
        session: String,
        hello: crate::plugin::PluginHello,
    },
    /// Create a new pane as a child of `parent_group`.
    NewPane {
        request_id: u64,
        parent_group: NodeId,
        kind: NewPaneKind,
        working_directory: NewPaneWorkingDirectory,
    },
    /// Close a pane (and terminate its PTY/process).
    ClosePane {
        pane_id: NodeId,
    },
    /// Move a tree node one step in `direction` (mirrors
    /// `Tree::move_node_one_step`).
    MoveNode {
        node_id: NodeId,
        direction: TreeMoveDirection,
    },
    /// Rename a group or pane. `short_title` is the short-form alternative
    /// `ilium-client`'s tree panel shows in place of `title` when the panel
    /// is too narrow for the full title -- `None` when the source of this
    /// rename has no distinct short form (e.g. a user typed it directly).
    RenameNode {
        node_id: NodeId,
        title: String,
        short_title: Option<String>,
        inferred_icon: Option<String>,
    },
    /// Notify the server that a pane's terminal viewport was resized (the
    /// client resizes its own rendering unconditionally; this tells the
    /// server to resize the underlying PTY to match).
    ResizePane {
        pane_id: NodeId,
        rows: u16,
        cols: u16,
        cause: PaneResizeCause,
    },
    /// Raw bytes already encoded for the terminal (arrow keys, control
    /// sequences, literal text) to write into a pane's PTY.
    KeyInput {
        pane_id: NodeId,
        bytes: Vec<u8>,
        submission: Option<PromptSubmissionSource>,
    },
    /// A mouse event to forward into a pane's PTY, already encoded per
    /// that pane's negotiated mouse protocol.
    MouseInput {
        pane_id: NodeId,
        kind: MouseEventKind,
        column: u16,
        row: u16,
        modifiers: MouseModifiers,
    },
    /// Detach this client connection without ending the session.
    Detach,
    /// End the session: kill every pane's process and tear down the tree.
    KillSession,
    /// Create a new group as a child of `parent_group` (`ilium_core::ROOT_ID`
    /// for a top-level group -- unlike `NewPane`, the domain tree itself
    /// allows a group directly under the session root, so this needs no
    /// "no group to target" fallback the way `NewPane`'s `parent_group`
    /// does server-side). Appended as the last variant (rather than next to
    /// `NewPane`, its closest conceptual neighbor) so it doesn't shift the
    /// bincode variant index of every request declared after it -- see
    /// `ilium-ipc`'s `a_bad_shape_frame_errors_instead_of_misparsing_as_the_wrong_variant`
    /// test, which pins specific cross-enum shape collisions.
    NewGroup {
        parent_group: NodeId,
        name: String,
    },
    /// Move `node_id` to become a child of `new_parent`, inserted at
    /// `index` within the new parent's children (`None` appends at the
    /// end). Mirrors `Tree::move_node` directly -- unlike `MoveNode`
    /// (`Tree::move_node_one_step`, a one-step sibling swap), this carries
    /// an arbitrary destination and index, for drag-and-drop and
    /// indent-into/out-of-group moves. Appended last for the same reason
    /// `NewGroup` is: keeps every earlier variant's bincode variant index
    /// stable.
    ReparentNode {
        node_id: NodeId,
        new_parent: NodeId,
        index: Option<usize>,
    },
    /// Proposes an automatic title that has no agent-session dependency
    /// (e.g. the plain-shell typed-command titler). Agent transcript titles
    /// use `SetSessionPaneTitle` so the server can verify their expected ID.
    /// Mirrors `Tree::set_automatic_pane_title`: the server applies it only
    /// while the pane hasn't been genuinely user-renamed, unlike `RenameNode`
    /// (which always wins and permanently marks the pane user-specified).
    /// `short_title` mirrors `RenameNode`'s field -- `None` from a source
    /// with no distinct short form (e.g. the plain-shell typed-command
    /// titler, which just echoes the command line).
    /// Appended last for the same reason `NewGroup`/`ReparentNode` are:
    /// keeps every earlier variant's bincode variant index stable.
    SetAutomaticPaneTitle {
        pane_id: NodeId,
        title: String,
        short_title: Option<String>,
        inferred_icon: Option<String>,
    },
    /// The client's active pane view changed: `pane_id` just became (or
    /// stopped being) the pane the user is currently looking at --
    /// entering/leaving pane focus, or switching directly from one pane to
    /// another. Drives `ilium-server`'s adaptive detection schedule: a
    /// focused pane polls on the loop's fastest tick regardless of its
    /// classified status, and the transition itself forces an immediate
    /// (debounced) recheck -- see `ilium-server::detection::force_check`.
    /// Appended last for the same reason `NewGroup`/`ReparentNode`/
    /// `SetAutomaticPaneTitle` are: keeps every earlier variant's bincode
    /// variant index stable.
    SetPaneFocus {
        pane_id: NodeId,
        focused: bool,
    },
    /// End the server process without clearing its crash-recovery snapshot.
    /// The next CLI attach can therefore launch a newly-built server and
    /// restore the same project session. Appended last to preserve every
    /// existing bincode discriminant.
    RestartServer,
    /// Persist a filesystem root in the tree. Directory reads remain a
    /// client-local concern; the server owns only this structural reference.
    NewFolder {
        parent_group: NodeId,
        path: PathBuf,
    },
    /// Adds one canonical directory-backed top-level project.
    NewProject {
        path: PathBuf,
    },
    /// Changes the working directory inherited by entries subsequently
    /// created under this project. Existing processes keep their cwd.
    ChangeProjectFolder {
        project_id: NodeId,
        path: PathBuf,
    },
    /// Create a persisted, file-backed kanban board under `parent_group`.
    NewBoard {
        parent_group: NodeId,
        name: String,
        storage: BoardStorage,
    },
    /// Atomically creates a split-view container and reparents the selected
    /// panes into it in the supplied order. An empty `pane_ids` list creates
    /// an empty split view.
    CreateSplitView {
        parent_group: NodeId,
        name: String,
        orientation: SplitOrientation,
        pane_ids: Vec<NodeId>,
    },
    /// Replaces the detached server's live sound configuration immediately.
    /// The client has already persisted the same value to `config.toml` so a
    /// future server process starts with it as well.
    UpdateSoundSettings {
        settings: SoundSettings,
    },
    /// Plays the current source once without changing any event checkbox.
    /// Used by the Sound settings tab's Preview row.
    PreviewSound {
        source: SoundSourceKind,
        file: Option<PathBuf>,
    },
    /// Replaces any pending input for `pane_id` and starts a detached-server
    /// countdown. The server converts this relative delay to one absolute
    /// deadline before broadcasting the authoritative tree snapshot.
    SchedulePaneInput {
        pane_id: NodeId,
        delay_seconds: u64,
        text: String,
        send_enter: bool,
    },
    /// Appends one prompt to the terminal's durable FIFO. Delivery is
    /// triggered only by the server detecting a future agent-finished state.
    EnqueuePrompt {
        pane_id: NodeId,
        text: String,
        delivery: PromptQueueDelivery,
    },
    /// Removes all pending prompts for a terminal pane.
    ClearPromptQueue {
        pane_id: NodeId,
    },
    /// Applies an LLM title only if `pane_id` still owns the exact session
    /// the client summarized. The server-side compare-and-set closes the
    /// race where `/resume` invalidates a session while a worker result is
    /// crossing IPC. `title_source` controls whether the still-current result
    /// remains automatic or records an explicit user-requested retitle.
    SetSessionPaneTitle {
        pane_id: NodeId,
        expected_session_id: String,
        /// Monotonic per-pane generation that changes whenever ilium sees
        /// the agent return to a fresh conversation. Prevents a worker that
        /// summarized the pre-clear screen from restoring its stale title.
        expected_title_generation: u64,
        expected_presentation_revision: u64,
        expected_process_id: Option<u32>,
        title: String,
        short_title: Option<String>,
        inferred_icon: Option<String>,
        title_source: PaneTitleSource,
    },
    /// Replaces everything under the session root with `plan`'s shape --
    /// mirrors `Tree::apply_restructure` directly. The server keeps the
    /// pre-restructure tree in a one-slot undo buffer before applying, so a
    /// single `RevertLastRestructure` can undo it. Appended last to keep
    /// every earlier variant's bincode discriminant stable.
    ApplyRestructurePlan {
        plan: RestructurePlan,
        title_observations: Vec<PaneTitleObservation>,
    },
    /// Restores the tree exactly as it was immediately before the most
    /// recent successfully-applied `ApplyRestructurePlan` on this server, if
    /// any is still held in its one-slot undo buffer. A no-op (surfaced as
    /// `ServerEvent::Error`) if the buffer is empty or has already been
    /// consumed by an earlier revert.
    RevertLastRestructure,
    /// Replaces only one top-level project's descendants. The plan must
    /// mention exactly that project's existing panes/folder roots.
    ApplyProjectRestructurePlan {
        project_id: NodeId,
        plan: RestructurePlan,
        /// Complete per-entry revision snapshot that the LLM input represented.
        /// The server applies valid plans after later activity, checkpointing
        /// only these revisions so anything newer remains eligible next time.
        inference_activity_revisions: Vec<NodeActivityRevision>,
        title_observations: Vec<PaneTitleObservation>,
    },
    /// Restores only `project_id` from its own latest restructure undo point.
    RevertProjectRestructure {
        project_id: NodeId,
    },
    /// Resolves an attach-time crash-recovery prompt for this session.
    ResolveSessionRecovery {
        restore: bool,
    },
    /// Applies the Debug tab's file-logging toggle to the already-running
    /// detached server. The client persists the same value before sending it,
    /// so future server/client processes start with the identical policy.
    UpdateDebugLogging {
        enabled: bool,
    },
    /// Applies the User Interface tab's agent-debug toggle to the detached
    /// server. Disabling capture retains existing history but stops new
    /// entries until recording is enabled again.
    UpdateAgentDebugMenu {
        enabled: bool,
    },
    /// Fetches one pane's retained history on demand. The optional sequence
    /// supports a cheap delta when reopening an already-cached log.
    GetPaneDebugLog {
        pane_id: NodeId,
        after_sequence: Option<u64>,
    },
    /// Records a client-owned observation such as an LLM title request or
    /// result. The server rejects stale agent-session/title generations,
    /// then stamps time, sequence, source, and current context itself.
    RecordAgentDebugEvent {
        pane_id: NodeId,
        expected_session_id: Option<String>,
        expected_title_generation: u64,
        event: AgentDebugEventDraft,
    },
    /// Assigns the durable bookmark state for any server-owned tree node.
    /// Appended to preserve every earlier bincode variant discriminant.
    SetNodeBookmarked {
        node_id: NodeId,
        is_bookmarked: bool,
    },
    /// Reports a successful client-owned editor or board content mutation.
    /// Terminal input/output is recorded directly by the server instead.
    RecordNodeActivity {
        node_id: NodeId,
    },
    /// Attaches an interactive client without replaying every terminal's
    /// retained byte journal. The client follows this with
    /// [`Self::SetVisiblePanes`]; newly visible panes recover exactly the
    /// missing journal tail before their live stream resumes. Keeping the
    /// original [`Self::Attach`] variant preserves the complete-replay
    /// contract for diagnostics and older one-shot consumers.
    AttachInteractive {
        session: String,
        hello: crate::plugin::PluginHello,
    },
    /// Replaces this connection's terminal-output subscription. Only panes
    /// occupying the right panel need live raw bytes; hidden panes remain
    /// authoritative in the server journal and recover on the next request
    /// that makes them visible. A split view supplies up to four pane ids.
    SetVisiblePanes {
        pane_ids: Vec<NodeId>,
    },
    /// Sets a container's or folder's expand/collapse state. Appended to
    /// preserve every earlier bincode variant discriminant.
    SetNodeExpanded {
        node_id: NodeId,
        expanded: bool,
    },
    /// Locks or unlocks a container's or folder's closed state -- see
    /// `ilium_core::Tree::set_node_locked_closed`. Appended to preserve
    /// every earlier bincode variant discriminant.
    SetNodeLockedClosed {
        node_id: NodeId,
        locked_closed: bool,
    },
    /// Reports the most recent user message a background worker found in
    /// the agent CLI's own session transcript (see
    /// `ilium-client`'s `transcript_context::recent_user_prompts`),
    /// preferred over live keystroke reconstruction when it disagrees --
    /// the transcript is the agent's own authoritative record, so it stays
    /// correct even when live tracking couldn't reconstruct a submission
    /// exactly (shell history recall, an unsupported escape sequence, ...).
    /// The server discards this when `expected_session_id` no longer
    /// matches the pane's current session, the same staleness guard
    /// `RecordAgentDebugEvent` uses. Appended to preserve every earlier
    /// bincode variant discriminant.
    ReportLastPromptFromTranscript {
        pane_id: NodeId,
        expected_session_id: String,
        last_prompt: String,
    },
    /// Executes and validates one probe without installing a monitor.
    CheckPaneProgressMonitor {
        request_id: u64,
        pane_id: NodeId,
        command: String,
    },
    /// Transactionally preflights and then adds one server-owned monitor
    /// beside the pane's other monitors. Re-sending an identical request for
    /// a still-registered monitor returns that monitor instead of a second
    /// one. The correlated result is
    /// [`ServerEvent::ProgressMonitorSetCompleted`].
    SetPaneProgressMonitor {
        request_id: u64,
        pane_id: NodeId,
        command: String,
        interval_seconds: u32,
    },
    /// Returns the live registration/report state of every monitor of one
    /// pane.
    GetPaneProgressMonitorStatus {
        request_id: u64,
        pane_id: NodeId,
    },
    /// Stops and removes one monitor (`Some(id)`) or every monitor (`None`)
    /// of `pane_id` and clears their presentation state. An ID that is not
    /// registered on the pane is rejected as stale.
    ClearPaneProgressMonitor {
        request_id: u64,
        pane_id: NodeId,
        expected_monitor_id: Option<u64>,
    },
    /// Applies the Settings tab's progress-monitor toggle to the
    /// already-running detached server -- same live-toggle shape as
    /// `UpdateDebugLogging`. The client persists the same value before
    /// sending it, so future server/client processes start with the
    /// identical policy. Appended to preserve every earlier bincode variant
    /// discriminant.
    UpdateProgressMonitorEnabled {
        enabled: bool,
    },
    /// Replaces the detached server's text-trigger rules immediately. The
    /// client persists the same value in `[text_triggers]` for future servers.
    /// Appended to preserve every earlier bincode variant discriminant.
    UpdateTextTriggers {
        settings: crate::TextTriggerSettings,
    },
    /// Inserts literal text into one terminal, then delivers a separate Enter
    /// after the receiving application has had time to process the insertion.
    /// Unlike `KeyInput`, this is a semantic submission, not a raw byte write:
    /// the server sends the text as one bracketed paste when the application
    /// negotiated it, so paste heuristics cannot turn the Enter into a newline.
    SubmitTerminalText {
        pane_id: NodeId,
        text: String,
        source: PromptSubmissionSource,
    },
    /// Announces that this connection hosts a voice session (an interactive
    /// TUI client) and can be offered typed sentences. One-shot CLI
    /// connections use the same attach handshake, so the server cannot infer
    /// this from `AttachInteractive`. Appended to preserve every earlier
    /// bincode variant discriminant.
    RegisterVoiceTextReceiver,
    /// `ilium voice say`: delivers sentences to the running voice session as
    /// if they had been spoken. The server offers them to registered clients
    /// (see [`ServerEvent::VoiceTextOffered`]) and answers this connection
    /// with [`ServerEvent::VoiceTextResult`]. `start_voice` allows the
    /// request to switch voice control on when it is off.
    SubmitVoiceText {
        request_id: u64,
        sentences: Vec<String>,
        start_voice: bool,
    },
    /// A voice-hosting client's answer to a [`ServerEvent::VoiceTextOffered`];
    /// the server relays it to the requesting connection.
    AnswerVoiceText {
        request_id: u64,
        result: crate::VoiceTextResult,
    },
    /// Read-only repository snapshot for the create-agent dialog.
    QueryRepoFacts {
        request_id: u64,
        project: NodeId,
    },
    /// Create a built-in agent in a new or existing Git worktree. The server
    /// validates the branch, path, and ownership against live Git state.
    CreateAgentInWorkspace {
        request_id: u64,
        parent_group: NodeId,
        provider: BuiltinAgentProvider,
        spec: WorkspaceCreateSpec,
        initial_input: Option<String>,
    },
    /// Request a full status probe outside the periodic lightweight poll.
    RefreshPaneGitStatus {
        pane_id: NodeId,
    },
    /// Remove an owned worktree after server-side safety checks. `force_path`
    /// is the exact path the user explicitly confirmed for forced removal.
    RemoveWorkspace {
        request_id: u64,
        pane_id: NodeId,
        force_path: Option<PathBuf>,
        /// Also delete the creation branch after removing this worktree.
        /// A forced branch delete requires the same path-named confirmation.
        remove_branch: bool,
    },
    /// Close with an explicit worktree disposition. The original `ClosePane`
    /// remains unchanged to preserve its positional bincode payload.
    ClosePaneWithWorkspaceDisposition {
        request_id: u64,
        pane_id: NodeId,
        disposition: WorkspaceDisposition,
    },
    /// On-demand retained/foreign inventory; append-only request discriminant.
    QueryWorkspaceInventory {
        request_id: u64,
        project: NodeId,
    },
    /// Removes exactly the confirmed retained generation, without manufacturing a pane.
    PruneWorkspace {
        request_id: u64,
        project: NodeId,
        target: WorkspacePruneTarget,
        mode: WorkspacePruneMode,
        branch_policy: WorkspacePruneBranchPolicy,
    },
    QueryWorkspaceCloseOffer {
        request_id: u64,
        pane_id: NodeId,
    },
    /// Replaces the server-owned agent detection intervals and custom
    /// signatures. Appended to keep all earlier bincode discriminants stable.
    UpdateAgentDetectionSettings {
        /// None for ordinary updates; Some identifies an exact value save.
        request_id: Option<u64>,
        settings: AgentDetectionSettings,
    },
    /// Stops the agent process tree inside `pane_id` but keeps the pane node
    /// and its last screen, so a client can freeze the viewport while it
    /// converts the agent's transcript. Answered with
    /// `ServerEvent::PaneProcessTerminated`. Appended for bincode stability.
    TerminatePaneProcess {
        pane_id: NodeId,
    },
    /// Atomically replaces the terminal pane `pane_id` with a fresh pane
    /// running `command_line` in the same parent, at the same position and
    /// launch directory, then tears the old pane down. A failed spawn leaves
    /// the old pane untouched (`ServerEvent::Error`). Appended for bincode
    /// stability.
    ReplacePaneWithCommand {
        pane_id: NodeId,
        command_line: String,
    },
    /// Stops an agent process and durably leaves the terminal pane frozen.
    /// Appended for bincode stability.
    FreezePane {
        pane_id: NodeId,
        resume_command: String,
    },
    /// Previews an unsaved sound-studio draft through the detached server.
    /// Appended to preserve every earlier bincode request discriminant.
    PreviewSoundSettings {
        settings: SoundSettings,
    },
    ApplyRecommendedProjectRestructurePlan {
        project_id: NodeId,
        plan: ilium_core::animation_recommendation::RecommendedRestructurePlan,
        inference_activity_revisions: Vec<NodeActivityRevision>,
        title_observations: Vec<PaneTitleObservation>,
    },
    /// Direct user terminal typing, paste, or explicit voice/control keys.
    /// Append-only variant keeps existing KeyInput bincode discriminants.
    UserKeyInput {
        pane_id: NodeId,
        bytes: Vec<u8>,
        submission: Option<PromptSubmissionSource>,
        /// Unique per Enter. The server binds this to the invocation after
        /// receipt-backed delivery; composition and paste have no token.
        prompt_epoch: Option<String>,
    },
    /// An exact user text record from the verified transcript suffix after
    /// the matching Enter. The server CAS-checks epoch and invocation.
    ReportAgentPromptFromTranscript {
        pane_id: NodeId,
        expected_session_id: String,
        prompt_epoch: String,
        last_prompt: String,
    },
    /// The client released its parser state for these hidden panes. The
    /// server forgets what it delivered for them, so the next time one is
    /// named by [`Self::SetVisiblePanes`] its journal is replayed in full
    /// rather than as a tail the client can no longer apply.
    DiscardTerminalDelivery {
        pane_ids: Vec<NodeId>,
    },
    /// Resumes a terminal pane from its server-persisted frozen origin.
    /// Preserve this historical position; new request variants are appended after it.
    UnfreezePane {
        pane_id: NodeId,
    },
    /// Applies or cancels Antigravity status-line work for already-open panes.
    /// Appended to preserve every existing bincode request discriminant.
    UpdateAntigravityStatusline {
        generation: u64,
        action: AntigravityStatuslineAction,
    },
    /// Held open by `ilium progress wait` until monitor `monitor_id` settles
    /// or is cleared. While the waiter's connection is alive the
    /// server returns the outcome here instead of typing it into the agent's
    /// composer. The correlated reply is [`ServerEvent::ProgressWaitCompleted`].
    /// Appended to preserve every existing bincode request discriminant.
    WaitPaneProgressMonitor {
        request_id: u64,
        pane_id: NodeId,
        monitor_id: u64,
    },
    /// Inserts literal text into one terminal as a paste, without pressing
    /// Enter. The server, which owns every pane's live terminal modes, picks
    /// the framing: one bracketed paste when the application negotiated it,
    /// plain bytes otherwise (refused for multi-line text, whose line breaks
    /// would act as Enter presses). Clients never know the modes of panes
    /// they have not rendered, so they must not decide this themselves.
    /// Appended to preserve every existing bincode request discriminant.
    PasteTerminalText {
        pane_id: NodeId,
        text: String,
    },
    /// Read one current screen for recap, without subscribing to terminal journals.
    /// Server bounds text at 64 KiB and reports busy/oversized/replaced panes explicitly.
    /// Appended to preserve all prior request discriminants.
    GetPaneRecapScreen {
        pane_id: NodeId,
    },
    /// Stores a recap a client produced for `pane_id`. The server never calls
    /// a model: it only fences the result (same live `session_id`, newest
    /// `recap_generation`) and keeps it. A `Batch` result replaces the stored
    /// short recap and keeps the stored long one; a `Manual` result replaces
    /// both (`long` must then be present).
    /// Appended to preserve all prior request discriminants.
    ApplyRecap {
        pane_id: NodeId,
        session_id: String,
        recap_generation: u64,
        trigger: RecapTrigger,
        short: String,
        long: Option<String>,
    },
    /// One envelope of plugin traffic from the client half (reference-host-ipc.md HST-100).
    /// Appended to preserve all prior request discriminants.
    Plugin(crate::plugin::PluginEnvelope),
    /// Asks for up to `max_bytes` of retained raw PTY output for `pane_id`
    /// whose journal sequences are below `before_sequence`, newest chunks
    /// first. Scrollback above a client's snapshot is loaded only when the
    /// user scrolls past what the client already holds, so attach never pays
    /// for it. The server answers with `TerminalHistory`.
    /// Appended to preserve all prior request discriminants.
    TerminalHistory {
        pane_id: NodeId,
        before_sequence: u64,
        max_bytes: u32,
    },
    /// Native resource authority; separate from plugins and shell monitors.
    Resource {
        request_id: u64,
        request: crate::resource::ResourceRequest,
    },
    /// Create a profile-backed agent in a new or existing workspace.
    /// Only identity crosses IPC; environment values are resolved by the server.
    CreateCustomAgentInWorkspace {
        request_id: u64,
        parent_group: NodeId,
        identity: ilium_core::custom_agent::CustomAgentIdentity,
        spec: WorkspaceCreateSpec,
        initial_input: Option<String>,
    },
    /// Replace this connection's visible-screen pattern subscription.
    SetStatusScreenWatches {
        revision: u64,
        watches: Vec<StatusScreenWatch>,
    },
    /// Read a bounded page from the session monitoring journal.
    MonitoringEvents {
        request_id: u64,
        query: crate::MonitoringQuery,
    },
    /// Advance one named consumer's acknowledged monitoring cursor.
    /// Authorize and durably audit one local automation write before its ordinary IPC requests.
    ControlWrite {
        request_id: u64,
        token: String,
        caller_pane: Option<NodeId>,
        operation: String,
    },
    MonitoringAck {
        request_id: u64,
        consumer: String,
        cursor: String,
    },
    /// Replace a pane and return a correlated PaneCreateFinished outcome.
    ReplacePaneWithCommandConfirmed {
        request_id: u64,
        pane_id: NodeId,
        command_line: String,
    },
    /// Secret-free polling projections and advisory operations.
    Polling {
        request_id: u64,
        operation: crate::polling::PollingOperation,
    },
    /// Private detector handshake; authority is the kernel peer and held lease,
    /// never this payload. Ordinary polling projections grant no evidence access.
    SubscribePollingEvidence {
        request_id: u64,
        subscription: crate::polling::PollingEvidenceSubscription,
    },
    /// Moves every pane and folder entry under one project to the project's
    /// top level and removes the groups and split views left empty.
    /// Appended last to keep every earlier bincode discriminant stable.
    FlattenProject {
        project_id: NodeId,
    },
}

/// Which client path produced a stored recap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecapTrigger {
    /// Short recap that rode in the project restructure call.
    Batch,
    /// Dedicated per-pane call (refresh click or recap popover) with both lengths.
    Manual,
}

impl ClientRequest {
    /// Stable, payload-free request name for process diagnostics. Keeping this
    /// exhaustive means every future IPC feature must make an explicit logging
    /// decision instead of silently disappearing from the major-action trail.
    pub const fn diagnostic_name(&self) -> &'static str {
        match self {
            Self::Polling { .. } => "polling",
            Self::SubscribePollingEvidence { .. } => "subscribe_polling_evidence",
            Self::MonitoringEvents { .. } => "monitoring_events",
            Self::MonitoringAck { .. } => "monitoring_ack",
            Self::ControlWrite { .. } => "control_write",
            Self::SetStatusScreenWatches { .. } => "set_status_screen_watches",
            Self::Resource { .. } => "resource",
            Self::Plugin(_) => "plugin",
            Self::TerminalHistory { .. } => "terminal_history",
            Self::GetPaneRecapScreen { .. } => "get_pane_recap_screen",
            Self::ApplyRecap { .. } => "apply_recap",
            Self::Attach { .. } => "attach",
            Self::UserKeyInput { .. } => "user_key_input",
            Self::ReportAgentPromptFromTranscript { .. } => "report_agent_prompt_from_transcript",
            Self::NewPane { .. } => "new_pane",
            Self::ClosePane { .. } => "close_pane",
            Self::MoveNode { .. } => "move_node",
            Self::RenameNode { .. } => "rename_node",
            Self::ResizePane { .. } => "resize_pane",
            Self::KeyInput { .. } => "key_input",
            Self::MouseInput { .. } => "mouse_input",
            Self::Detach => "detach",
            Self::KillSession => "kill_session",
            Self::NewGroup { .. } => "new_group",
            Self::ReparentNode { .. } => "reparent_node",
            Self::FlattenProject { .. } => "flatten_project",
            Self::SetAutomaticPaneTitle { .. } => "set_automatic_pane_title",
            Self::SetPaneFocus { .. } => "set_pane_focus",
            Self::RestartServer => "restart_server",
            Self::NewFolder { .. } => "new_folder",
            Self::NewProject { .. } => "new_project",
            Self::ChangeProjectFolder { .. } => "change_project_folder",
            Self::NewBoard { .. } => "new_board",
            Self::CreateSplitView { .. } => "create_split_view",
            Self::UpdateSoundSettings { .. } => "update_sound_settings",
            Self::PreviewSound { .. } => "preview_sound",
            Self::ApplyRecommendedProjectRestructurePlan { .. } => {
                "apply_recommended_project_restructure_plan"
            }
            Self::PreviewSoundSettings { .. } => "preview_sound_settings",
            Self::SchedulePaneInput { .. } => "schedule_pane_input",
            Self::EnqueuePrompt { .. } => "enqueue_prompt",
            Self::ClearPromptQueue { .. } => "clear_prompt_queue",
            Self::SetSessionPaneTitle { .. } => "set_session_pane_title",
            Self::ApplyRestructurePlan { .. } => "apply_restructure_plan",
            Self::RevertLastRestructure => "revert_last_restructure",
            Self::ApplyProjectRestructurePlan { .. } => "apply_project_restructure_plan",
            Self::RevertProjectRestructure { .. } => "revert_project_restructure",
            Self::ResolveSessionRecovery { .. } => "resolve_session_recovery",
            Self::UpdateDebugLogging { .. } => "update_debug_logging",
            Self::UpdateAgentDebugMenu { .. } => "update_agent_debug_menu",
            Self::GetPaneDebugLog { .. } => "get_pane_debug_log",
            Self::RecordAgentDebugEvent { .. } => "record_agent_debug_event",
            Self::SetNodeBookmarked { .. } => "set_node_bookmarked",
            Self::RecordNodeActivity { .. } => "record_node_activity",
            Self::AttachInteractive { .. } => "attach_interactive",
            Self::SetVisiblePanes { .. } => "set_visible_panes",
            Self::DiscardTerminalDelivery { .. } => "discard_terminal_delivery",
            Self::SetNodeExpanded { .. } => "set_node_expanded",
            Self::SetNodeLockedClosed { .. } => "set_node_locked_closed",
            Self::ReportLastPromptFromTranscript { .. } => "report_last_prompt_from_transcript",
            Self::CheckPaneProgressMonitor { .. } => "check_pane_progress_monitor",
            Self::SetPaneProgressMonitor { .. } => "set_pane_progress_monitor",
            Self::GetPaneProgressMonitorStatus { .. } => "get_pane_progress_monitor_status",
            Self::ClearPaneProgressMonitor { .. } => "clear_pane_progress_monitor",
            Self::WaitPaneProgressMonitor { .. } => "wait_pane_progress_monitor",
            Self::PasteTerminalText { .. } => "paste_terminal_text",
            Self::UpdateProgressMonitorEnabled { .. } => "update_progress_monitor_enabled",
            Self::UpdateTextTriggers { .. } => "update_text_triggers",
            Self::SubmitTerminalText { .. } => "submit_terminal_text",
            Self::RegisterVoiceTextReceiver => "register_voice_text_receiver",
            Self::SubmitVoiceText { .. } => "submit_voice_text",
            Self::AnswerVoiceText { .. } => "answer_voice_text",
            Self::QueryWorkspaceInventory { .. } => "query_workspace_inventory",
            Self::PruneWorkspace { .. } => "prune_workspace",
            Self::QueryWorkspaceCloseOffer { .. } => "query_workspace_close_offer",
            Self::UpdateAgentDetectionSettings { .. } => "update_agent_detection_settings",
            Self::TerminatePaneProcess { .. } => "terminate_pane_process",
            Self::ReplacePaneWithCommand { .. } => "replace_pane_with_command",
            Self::ReplacePaneWithCommandConfirmed { .. } => "replace_pane_with_command_confirmed",
            Self::FreezePane { .. } => "freeze_pane",
            Self::UnfreezePane { .. } => "unfreeze_pane",
            Self::UpdateAntigravityStatusline { .. } => "update_antigravity_statusline",
            Self::QueryRepoFacts { .. } => "query_repo_facts",
            Self::CreateAgentInWorkspace { .. } => "create_agent_in_workspace",
            Self::CreateCustomAgentInWorkspace { .. } => "create_custom_agent_in_workspace",
            Self::RefreshPaneGitStatus { .. } => "refresh_pane_git_status",
            Self::RemoveWorkspace { .. } => "remove_workspace",
            Self::ClosePaneWithWorkspaceDisposition { .. } => {
                "close_pane_with_workspace_disposition"
            }
        }
    }

    /// High-frequency presentation/input traffic is available at `debug`
    /// level; structural, lifecycle, scheduling, and settings requests form
    /// the normal `info`-level major-action trail.
    pub const fn is_high_frequency_diagnostic(&self) -> bool {
        matches!(
            self,
            Self::ResizePane { .. }
                | Self::KeyInput {
                    submission: None,
                    ..
                }
                | Self::UserKeyInput {
                    submission: None,
                    ..
                }
                | Self::MouseInput { .. }
                | Self::SetPaneFocus { .. }
                | Self::RecordNodeActivity { .. }
                | Self::SetVisiblePanes { .. }
                | Self::DiscardTerminalDelivery { .. }
        )
    }
}

/// Events pushed from `ilium-server` to `ilium-client`, asynchronously
/// -- not a request/response pair, since the server pushes tree changes
/// and terminal output as they happen rather than waiting to be polled.
/// One detector decision and the observation that justified it. The rule is
/// the detector's predicate description; it must never claim a regex was used
/// when the detector used structural or substring matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectionReason {
    pub rule: String,
    pub observed: Option<String>,
    pub context: String,
}

/// Last server-applied identity, activity, and goal evidence for one pane.
/// `applied_status` lets a client reject evidence from a different displayed
/// state while an incremental status event and its evidence cross IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneDetectionEvidence {
    /// Time of the last successful server-applied classification, not receipt time.
    pub observed_at_unix_millis: u64,
    /// Maximum age for presenting this observation as current.
    pub stale_after_millis: u64,
    pub applied_status: PaneStatus,
    pub identity: Option<DetectionReason>,
    pub activity: Option<DetectionReason>,
    pub goal: Option<DetectionReason>,
}

/// An unresolved blocking failure, attributed to a tree node or the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockingError {
    pub node_id: Option<NodeId>,
    pub operation: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerEvent {
    /// The full current tree. Sent on attach and after any structural
    /// change (pane/group create, close, move, rename) rather than a
    /// diff: the tree is small (session/group/pane metadata only, no
    /// terminal content) and a full snapshot means the client can never
    /// drift from the server by missing one incremental update -- the
    /// simplicity is worth more here than the bytes saved by diffing.
    TreeSnapshot(Tree),
    /// One or more consecutive raw PTY output chunks for `pane_id`, in the
    /// order they were produced. `first_sequence` and `sequence` bound the
    /// exact contiguous source range included in `bytes`, allowing recovery
    /// to reject both gaps and partial overlap after replay. Sent as raw bytes rather than a `vt100::Screen`
    /// cell-diff: `vt100::Screen` doesn't implement `Serialize`, and the
    /// client already needs its own `vt100::Parser` per pane to drive
    /// `tui-term` rendering, so feeding it the same byte stream the
    /// server's parser sees keeps both sides' screens derived from one
    /// source of truth instead of the server pre-computing a diff format
    /// the client would just re-derive cells from anyway. Trades some
    /// wire bytes (a full escape sequence vs. a minimal cell delta) for
    /// not needing a second, IPC-specific screen-diff representation.
    ScreenUpdate {
        pane_id: NodeId,
        /// Oldest pane-local PTY journal chunk represented by `bytes`.
        /// A merged event can cover several chunks, so this boundary lets a
        /// receiver reject partial overlap instead of duplicating its prefix.
        first_sequence: u64,
        /// Newest pane-local PTY journal chunk represented by `bytes`.
        sequence: u64,
        #[serde(with = "crate::terminal_bytes")]
        bytes: Vec<u8>,
    },
    /// The current screen of `pane_id` as a self-contained formatted byte
    /// stream, sent ahead of a large history replay. A receiver shows it
    /// while the replay is still arriving; it never changes the receiver's
    /// retained history, and the next replay or update replaces it.
    ScreenPreview {
        pane_id: NodeId,
        /// Journal sequence the screen reflects. The receiver keeps this
        /// screen on display until its parser reaches this sequence.
        through_sequence: u64,
        #[serde(with = "crate::terminal_bytes")]
        bytes: Vec<u8>,
    },
    /// A pane's detected status changed (agent identity/activity, or
    /// editor dirty state).
    PaneStatusChanged {
        pane_id: NodeId,
        status: PaneStatus,
    },
    /// Something went wrong that the client should surface to the user
    /// (e.g. a pane failed to spawn). Not used for routine
    /// request-rejected cases that have a more specific event already.
    Error {
        message: String,
    },
    /// An agent pane's session/thread ID was just discovered (see
    /// `ilium-server`'s `session_id` module) -- sent whenever the active
    /// agent session changes. Kept separate from
    /// `PaneStatusChanged` rather than added as a field on `PaneStatus`'s
    /// `Agent` variant: a session ID doesn't affect how a pane is
    /// displayed, and `PaneStatusChanged` already broadcasts far more
    /// often (every detection tick a pane's activity changes) than a
    /// session ID -- which changes much less often -- needs to travel.
    PaneSessionIdResolved {
        pane_id: NodeId,
        session_id: String,
        /// Exact detected agent process that owns this verified transcript.
        /// `None` is retained only as a defensive representation for an
        /// inconsistent restored runtime; normal discovery always supplies it.
        process_id: Option<u32>,
        /// Verified Linux pidfs inode of the captured process owning this session.
        /// Absent if the server could not establish process custody.
        process_identity_inode: Option<u64>,
        title_generation: u64,
        /// Absolute transcript path the server verified for `session_id`, when
        /// discovery reached it through an exact-PID descriptor. Clients treat
        /// it as a hint and re-verify it before use; `None` means the client
        /// must find the transcript itself.
        transcript_path: Option<PathBuf>,
    },
    /// The previously resolved ID no longer belongs to the detected agent
    /// process (the agent exited or its class changed). Clients must discard
    /// every title-inference cache keyed by that stale identity.
    PaneSessionIdCleared {
        pane_id: NodeId,
        title_generation: u64,
    },
    /// Replays the server-owned path for an editor pane when a client
    /// attaches to an already-restored session. Editor buffers stay local to
    /// each client, but the path is required to create that local buffer.
    PaneEditorPathResolved {
        pane_id: NodeId,
        path: Option<PathBuf>,
    },
    /// A bounded replay of all terminal output retained by the server when a
    /// client attaches. It is sent after `TreeSnapshot` and before live
    /// output is allowed to win the connection writer's priority, so a
    /// reattached client can reconstruct its local `vt100` scrollback.
    ///
    /// `through_sequence` identifies the newest chunk included in `bytes`.
    /// Live `ScreenUpdate`s at or below that sequence are duplicates queued
    /// while the attach was in flight and must be ignored by the client.
    /// Appended last to preserve every existing bincode discriminant.
    TerminalReplay {
        pane_id: NodeId,
        through_sequence: u64,
        #[serde(with = "crate::terminal_bytes")]
        bytes: Vec<u8>,
        is_complete: bool,
    },
    /// An agent's visible conversation was cleared. Clients discard local
    /// title-worker state; a separate `PaneSessionIdCleared` accompanies
    /// Claude/Codex `/clear`, and the following tree snapshot shows `<new>`.
    /// Appended last to preserve every existing bincode discriminant.
    PaneSessionTitleCleared {
        pane_id: NodeId,
        title_generation: u64,
    },
    /// A stored session snapshot awaits an explicit recovery decision.
    SessionRecoveryAvailable {
        pane_count: usize,
    },
    /// The complete attach-time state stream has been delivered: tree,
    /// terminal replay, agent session identities, and editor paths. This is
    /// intentionally later than the first `TreeSnapshot`, so startup actions
    /// cannot race partially reconstructed client state.
    InitialStateSyncComplete,
    /// A semantically identified prompt or command was accepted by the PTY.
    /// Emitted only after the full write succeeds; consumers must never infer
    /// submissions by scanning arbitrary key or paste bytes for carriage
    /// returns.
    PanePromptSubmitted {
        pane_id: NodeId,
        source: PromptSubmissionSource,
    },
    /// The detached server accepted a live Debug logging update. Every
    /// attached client applies this to its own process writer and rendered
    /// setting without echoing another request back to the server. Appended
    /// last to preserve every existing bincode discriminant.
    DebugLoggingChanged {
        enabled: bool,
    },
    /// The server accepted a live agent-debug recording/menu update.
    AgentDebugMenuChanged {
        enabled: bool,
    },
    /// One on-demand retained history response. `through_sequence` is the
    /// newest server sequence known even when the requested delta is empty.
    PaneDebugLogSnapshot {
        pane_id: NodeId,
        through_sequence: u64,
        retained_from_sequence: u64,
        dropped_entry_count: u64,
        entries: Vec<AgentDebugEntry>,
    },
    /// One accepted live append. Unchanged detection polls never reach IPC;
    /// clients still merge by authoritative `sequence` so replay/live races
    /// cannot duplicate an event.
    PaneDebugEntryAppended {
        pane_id: NodeId,
        entry: AgentDebugEntry,
    },
    /// One accepted content/structure edge. Clients update the matching
    /// revision and independently decide whether it is unread for this view.
    NodeActivityChanged {
        node_id: NodeId,
        activity_revision: u64,
    },
    /// One user-focus interval acknowledged all activity through this exact
    /// revision. This is independent from project restructure checkpoints.
    NodeFocusCheckpointChanged {
        node_id: NodeId,
        activity_revision: u64,
    },
    /// Confirms that the server atomically applied and checkpointed a project
    /// restructure rather than merely receiving an LLM result client-side.
    ProjectRestructureApplied {
        project_id: NodeId,
        checkpoint_activity_revisions: Vec<NodeActivityRevision>,
    },
    /// Correlates a structurally invalid apply with the project job that
    /// initiated it, keeping the footer state truthful.
    ProjectRestructureRejected {
        project_id: NodeId,
        message: String,
    },
    /// A terminal pane's exactly-reconstructed last submitted line changed
    /// (see `ilium_core::Tree::set_last_prompt`). Sent as its own lightweight
    /// event rather than folded into `PanePromptSubmitted` because most
    /// consumers of that event (retitle/debug triggers) don't need the text,
    /// and rather than a full `TreeSnapshot` because this can fire on every
    /// Enter press in a busy pane. Appended last to preserve every existing
    /// bincode discriminant.
    PaneLastPromptChanged {
        pane_id: NodeId,
        last_prompt: Option<String>,
    },
    /// A pane's progress monitors changed: a new tick was parsed, a monitor
    /// was registered, or one was removed by `ClearPaneProgressMonitor`, pane
    /// close, or the server's own progress-monitor setting being disabled
    /// mid-run. Carries the pane's complete monitor list (empty when none is
    /// left), so coalescing keeps only the newest list per pane.
    PaneProgressChanged {
        pane_id: NodeId,
        /// Keeps the former `Option` wire layout for zero or one monitor, so
        /// a new client still decodes this event from an older server.
        #[serde(with = "ilium_core::option_compatible_list")]
        progress_monitors: Vec<PaneProgress>,
    },
    /// The detached server accepted a live progress-monitor-enabled update --
    /// same shape as `DebugLoggingChanged`. Appended last to preserve every
    /// existing bincode discriminant.
    ProgressMonitorEnabledChanged {
        enabled: bool,
    },
    /// The detached server accepted a live text-trigger update. Every
    /// attached client converges its rendered settings without sending a
    /// request back to the server.
    TextTriggersChanged {
        settings: crate::TextTriggerSettings,
    },
    /// Correlated result of a one-shot progress probe validation.
    ProgressMonitorCheckCompleted {
        request_id: u64,
        pane_id: NodeId,
        result: Result<ProgressMonitorPreflight, ProgressMonitorRejection>,
    },
    /// Correlated positive or negative registration transaction result.
    ProgressMonitorSetCompleted {
        request_id: u64,
        pane_id: NodeId,
        result: Result<ProgressMonitorAccepted, ProgressMonitorRejection>,
    },
    /// Correlated live status response.
    ProgressMonitorStatusReported {
        request_id: u64,
        pane_id: NodeId,
        result: Result<ProgressMonitorStatus, ProgressMonitorRejection>,
    },
    /// Confirms a clear with the removed monitor ids (empty when the pane
    /// had no monitor).
    ProgressMonitorCleared {
        request_id: u64,
        pane_id: NodeId,
        /// Keeps the former `Result<Option<u64>, _>` wire layout when at most
        /// one monitor was removed.
        #[serde(with = "ilium_core::option_compatible_list::in_result")]
        result: Result<Vec<u64>, ProgressMonitorRejection>,
    },
    /// A `SubmitVoiceText` offered to this one voice-hosting client. Sent
    /// only to the registered client currently being asked (never broadcast),
    /// so exactly one voice session can act on the text. The client answers
    /// with `AnswerVoiceText`. Appended last to preserve every existing
    /// bincode discriminant.
    VoiceTextOffered {
        request_id: u64,
        sentences: Vec<String>,
        start_voice: bool,
    },
    /// Correlated outcome of a `SubmitVoiceText`, sent to the requesting
    /// connection only.
    VoiceTextResult {
        request_id: u64,
        result: crate::VoiceTextResult,
    },
    /// Correlated result of `QueryRepoFacts`; errors are scoped to this
    /// request so concurrent dialogs cannot consume one another's response.
    RepoFactsReported {
        request_id: u64,
        project: NodeId,
        result: Result<RepoFacts, String>,
    },
    /// Creation stages are sent to the requesting connection only.
    WorkspaceCreateProgress {
        request_id: u64,
        stage: WorkspaceCreateStage,
    },
    /// Correlated success once the pane exists in the authoritative tree.
    WorkspaceCreated {
        request_id: u64,
        pane_id: NodeId,
    },
    /// Correlated creation failure; no half-created pane is left behind.
    WorkspaceCreateFailed {
        request_id: u64,
        error: String,
    },
    /// The latest server-owned runtime status for one workspace pane.
    PaneGitStatusChanged {
        pane_id: NodeId,
        status: WorkspaceGitStatus,
    },
    /// Correlated result of a successful worktree removal.
    WorkspaceRemoved {
        request_id: u64,
        pane_id: NodeId,
    },
    /// Legacy refusal or uncertain completion. Read reasons: this event alone
    /// does not prove that a removal command left the checkout/files intact.
    WorkspaceRemovalBlocked {
        request_id: u64,
        pane_id: NodeId,
        reasons: Vec<String>,
    },
    /// Only clients that issue the new query receive this append-only response.
    WorkspaceInventoryReported {
        request_id: u64,
        project: NodeId,
        result: Result<WorkspaceInventory, String>,
    },
    /// Sent only to the requesting connection; includes the confirmed identity.
    WorkspacePruneCompleted {
        request_id: u64,
        project: NodeId,
        target: WorkspacePruneTarget,
        result: WorkspacePruneResult,
    },
    WorkspaceCloseOfferReported {
        request_id: u64,
        pane_id: NodeId,
        can_offer: bool,
    },
    /// Server-owned detector evidence, independent of optional debug logs.
    /// Sent after the applied status on live updates and replayed on attach.
    /// Appended to preserve older bincode discriminants.
    PaneDetectionEvidenceChanged {
        pane_id: NodeId,
        evidence: PaneDetectionEvidence,
    },
    /// One attach/reconnect boundary for the tree and the exact detector
    /// evidence captured under the same server locks. Replaces prior client
    /// evidence wholesale, so a reused pane ID cannot keep an old WHY line.
    PaneStateSnapshot {
        tree: Tree,
        detection_evidence: Vec<(NodeId, PaneDetectionEvidence)>,
    },
    /// One live detector decision: the status and its selected provenance
    /// share a single event boundary, including when the status changes.
    PaneDetectedStateChanged {
        pane_id: NodeId,
        status: PaneStatus,
        evidence: PaneDetectionEvidence,
    },
    /// Current authoritative detection settings on attach, and the accepted
    /// settings after any client updates. Rejections are sent only to the
    /// requesting connection; successful values are broadcast to all clients.
    /// Appended to preserve existing bincode discriminants.
    AgentDetectionSettingsChanged {
        /// Attach/broadcast use None. A correlated result goes to its requester.
        request_id: Option<u64>,
        result: Result<AgentDetectionSettings, AgentDetectionSettingsError>,
    },
    /// Outcome of `ClientRequest::TerminatePaneProcess`: `Ok` only after the
    /// pane's process tree is proven stopped. Sent to the requester only.
    /// Appended to preserve existing bincode discriminants.
    PaneProcessTerminated {
        pane_id: NodeId,
        result: Result<(), String>,
    },
    /// Outcome of `ClientRequest::FreezePane`; successful frozen origins are
    /// retained in the crash-recovery snapshot and restore as inert panes.
    PaneFrozen {
        pane_id: NodeId,
        result: Result<(), String>,
    },
    /// Rejected resize, correlated with the requested geometry so the client
    /// can allow an explicit retry without invalidating a newer request.
    /// Appended to preserve existing bincode discriminants.
    PaneResizeRejected {
        pane_id: NodeId,
        rows: u16,
        cols: u16,
        message: String,
    },
    /// Reports whether the requesting client's Antigravity status-line action
    /// was processed by every eligible live pane; disabling clients use this
    /// fence before restoring the saved settings JSON.
    /// Appended to preserve existing bincode discriminants.
    AntigravityStatuslineCompleted {
        generation: u64,
        result: Result<(), String>,
    },
    /// Correlated reply to `WaitPaneProgressMonitor`, sent once the waited
    /// monitor settles, is replaced, or is cleared.
    /// Appended to preserve existing bincode discriminants.
    ProgressWaitCompleted {
        request_id: u64,
        pane_id: NodeId,
        result: Result<ProgressWaitOutcome, ProgressMonitorRejection>,
    },
    /// Result of a requested Sound Studio preview after server-owned playback.
    /// Appended to preserve existing bincode discriminants.
    SoundPreviewCompleted {
        succeeded: bool,
    },
    /// One pane changed without moving (a new title, a presentation
    /// revision). Replaces that node in the client's tree; sending it instead
    /// of `TreeSnapshot` keeps a title change O(1) on the wire however many
    /// panes the session holds. Structural changes still send a snapshot.
    /// Appended to preserve existing bincode discriminants.
    PaneNodeChanged(Box<ilium_core::Node>),
    /// Direct, bounded reply to GetPaneRecapScreen; no retained journal is read.
    /// Appended to preserve all prior event discriminants.
    PaneRecapScreen {
        pane_id: NodeId,
        result: Result<String, String>,
    },
    /// Authoritative unresolved errors, replayed on attachment and recovery.
    BlockingErrorsSnapshot {
        errors: Vec<BlockingError>,
    },
    /// Exactly one terminal outcome for an admitted pane creation request.
    PaneCreateFinished {
        request_id: u64,
        result: Result<NodeId, String>,
    },
    /// A recap was stored (or replayed on attach). Carries the fence the
    /// server accepted it under and the texts now held, so every client
    /// shows the same recap. `long` is `None` until a manual recap exists.
    /// Appended to preserve all prior event discriminants.
    RecapUpdated {
        pane_id: NodeId,
        session_id: String,
        recap_generation: u64,
        trigger: RecapTrigger,
        short: String,
        long: Option<String>,
    },
    /// One envelope of plugin traffic from the server half (reference-host-ipc.md HST-100).
    /// Appended to preserve all prior event discriminants.
    Plugin(crate::plugin::PluginEnvelope),
    /// A contribution snapshot or increment (reference-host-ipc.md HST-107).
    Contributions(crate::plugin::ContributionDelta),
    /// The server refused the connection or an envelope (reference-host-ipc.md HST-103).
    Rejected(crate::plugin::Rejection),
    /// The current screen of a pane at `through_sequence`, rebuilt as escape
    /// bytes (see `ilium-pty`'s snapshot encoding). Sent on attach instead of
    /// the whole retained journal: the client applies it at once and renders
    /// the pane, and live `ScreenUpdate`s with `sequence <= through_sequence`
    /// are duplicates to ignore. `is_complete` is false when output older than
    /// this screen was dropped by the server's retention cap.
    /// Appended to preserve all prior event discriminants.
    TerminalSnapshot {
        pane_id: NodeId,
        through_sequence: u64,
        #[serde(with = "crate::terminal_bytes")]
        bytes: Vec<u8>,
        is_complete: bool,
    },
    /// Raw retained output answering `ClientRequest::TerminalHistory`:
    /// chunks `first_sequence..before_sequence` concatenated oldest first.
    /// `reaches_journal_start` is true when nothing older than `first_sequence`
    /// was ever dropped, so the client can stop asking. An empty `bytes` with
    /// `reaches_journal_start` also covers a pane that no longer exists.
    /// Appended to preserve all prior event discriminants.
    TerminalHistory {
        pane_id: NodeId,
        first_sequence: u64,
        before_sequence: u64,
        #[serde(with = "crate::terminal_bytes")]
        bytes: Vec<u8>,
        reaches_journal_start: bool,
    },
    ResourceObservationFailed {
        message: String,
    },
    ResourceSnapshot {
        active_waits: Vec<(NodeId, ilium_core::resource_queue::ReservationId)>,
        wait_revision: u64,
        catalog: ilium_core::resource_queue::ResourceCatalog,
        clock: ilium_core::resource_queue::ResourceClock,
        local_invocations: Vec<ilium_core::resource_queue::AgentIdentity>,
        navigable_reservations: Vec<ilium_core::resource_queue::ReservationId>,
    },
    ResourceResult {
        request_id: u64,
        result: Result<Box<crate::resource::ResourceReply>, crate::resource::ResourceError>,
    },
    ResourceWaitChanged {
        wait_revision: u64,
        pane_id: NodeId,
        reservation_id: Option<ilium_core::resource_queue::ReservationId>,
    },
    /// Non-secret profile identity for a pane, or None when conversion clears it.
    PaneCustomAgentIdentity {
        pane_id: NodeId,
        identity: Option<ilium_core::custom_agent::CustomAgentIdentity>,
    },
    /// Monotonic revision and age of a server-observed pane activity edge.
    /// Appended to preserve earlier event discriminants.
    PaneRecentActivity {
        pane_id: NodeId,
        revision: u64,
        age_millis: u64,
    },
    /// Connection-local screen pattern results; terminal contents never leave
    /// the server as part of this event.
    StatusScreenObserved(StatusScreenObservation),
    /// A `SetStatusScreenWatches` revision was refused as a whole; appended
    /// to preserve earlier event discriminants.
    StatusScreenWatchesRejected(StatusScreenWatchRejection),
    /// A bounded monitoring page or a query validation error.
    MonitoringEvents {
        request_id: u64,
        result: Result<String, String>,
    },
    /// The resulting acknowledged cursor, or a validation error.
    ControlWrite {
        request_id: u64,
        result: Result<(), String>,
    },
    MonitoringAck {
        request_id: u64,
        result: Result<String, String>,
    },
    /// Correlated polling projection; private activity is never included.
    Polling {
        request_id: u64,
        reply: crate::polling::PollingReply,
    },
    /// Private direct delivery; never place this on the session event bus.
    PollingEvidence {
        subscription_id: u64,
        event: crate::polling::PollingFeedEvent,
    },
}

impl ServerEvent {
    /// The variant's name, for per-variant traffic diagnostics. A plain
    /// match keeps it allocation-free on the server's per-frame send path.
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::TreeSnapshot { .. } => "TreeSnapshot",
            Self::ScreenUpdate { .. } => "ScreenUpdate",
            Self::ScreenPreview { .. } => "ScreenPreview",
            Self::PaneStatusChanged { .. } => "PaneStatusChanged",
            Self::Error { .. } => "Error",
            Self::PaneSessionIdResolved { .. } => "PaneSessionIdResolved",
            Self::PaneSessionIdCleared { .. } => "PaneSessionIdCleared",
            Self::PaneEditorPathResolved { .. } => "PaneEditorPathResolved",
            Self::TerminalReplay { .. } => "TerminalReplay",
            Self::PaneSessionTitleCleared { .. } => "PaneSessionTitleCleared",
            Self::SessionRecoveryAvailable { .. } => "SessionRecoveryAvailable",
            Self::InitialStateSyncComplete { .. } => "InitialStateSyncComplete",
            Self::PanePromptSubmitted { .. } => "PanePromptSubmitted",
            Self::DebugLoggingChanged { .. } => "DebugLoggingChanged",
            Self::AgentDebugMenuChanged { .. } => "AgentDebugMenuChanged",
            Self::PaneDebugLogSnapshot { .. } => "PaneDebugLogSnapshot",
            Self::PaneDebugEntryAppended { .. } => "PaneDebugEntryAppended",
            Self::NodeActivityChanged { .. } => "NodeActivityChanged",
            Self::NodeFocusCheckpointChanged { .. } => "NodeFocusCheckpointChanged",
            Self::ProjectRestructureApplied { .. } => "ProjectRestructureApplied",
            Self::ProjectRestructureRejected { .. } => "ProjectRestructureRejected",
            Self::PaneLastPromptChanged { .. } => "PaneLastPromptChanged",
            Self::PaneProgressChanged { .. } => "PaneProgressChanged",
            Self::ProgressMonitorEnabledChanged { .. } => "ProgressMonitorEnabledChanged",
            Self::TextTriggersChanged { .. } => "TextTriggersChanged",
            Self::ProgressMonitorCheckCompleted { .. } => "ProgressMonitorCheckCompleted",
            Self::ProgressMonitorSetCompleted { .. } => "ProgressMonitorSetCompleted",
            Self::ProgressMonitorStatusReported { .. } => "ProgressMonitorStatusReported",
            Self::ProgressMonitorCleared { .. } => "ProgressMonitorCleared",
            Self::VoiceTextOffered { .. } => "VoiceTextOffered",
            Self::VoiceTextResult { .. } => "VoiceTextResult",
            Self::RepoFactsReported { .. } => "RepoFactsReported",
            Self::WorkspaceCreateProgress { .. } => "WorkspaceCreateProgress",
            Self::WorkspaceCreated { .. } => "WorkspaceCreated",
            Self::WorkspaceCreateFailed { .. } => "WorkspaceCreateFailed",
            Self::PaneGitStatusChanged { .. } => "PaneGitStatusChanged",
            Self::WorkspaceRemoved { .. } => "WorkspaceRemoved",
            Self::WorkspaceRemovalBlocked { .. } => "WorkspaceRemovalBlocked",
            Self::WorkspaceInventoryReported { .. } => "WorkspaceInventoryReported",
            Self::WorkspacePruneCompleted { .. } => "WorkspacePruneCompleted",
            Self::WorkspaceCloseOfferReported { .. } => "WorkspaceCloseOfferReported",
            Self::PaneDetectionEvidenceChanged { .. } => "PaneDetectionEvidenceChanged",
            Self::PaneStateSnapshot { .. } => "PaneStateSnapshot",
            Self::PaneDetectedStateChanged { .. } => "PaneDetectedStateChanged",
            Self::AgentDetectionSettingsChanged { .. } => "AgentDetectionSettingsChanged",
            Self::PaneProcessTerminated { .. } => "PaneProcessTerminated",
            Self::PaneFrozen { .. } => "PaneFrozen",
            Self::PaneResizeRejected { .. } => "PaneResizeRejected",
            Self::AntigravityStatuslineCompleted { .. } => "AntigravityStatuslineCompleted",
            Self::ProgressWaitCompleted { .. } => "ProgressWaitCompleted",
            Self::SoundPreviewCompleted { .. } => "SoundPreviewCompleted",
            Self::PaneNodeChanged { .. } => "PaneNodeChanged",
            Self::PaneRecapScreen { .. } => "PaneRecapScreen",
            Self::BlockingErrorsSnapshot { .. } => "BlockingErrorsSnapshot",
            Self::PaneCreateFinished { .. } => "PaneCreateFinished",
            Self::RecapUpdated { .. } => "RecapUpdated",
            Self::Plugin { .. } => "Plugin",
            Self::Contributions { .. } => "Contributions",
            Self::Rejected { .. } => "Rejected",
            Self::TerminalSnapshot { .. } => "TerminalSnapshot",
            Self::TerminalHistory { .. } => "TerminalHistory",
            Self::ResourceObservationFailed { .. } => "ResourceObservationFailed",
            Self::ResourceSnapshot { .. } => "ResourceSnapshot",
            Self::ResourceResult { .. } => "ResourceResult",
            Self::ResourceWaitChanged { .. } => "ResourceWaitChanged",
            Self::PaneCustomAgentIdentity { .. } => "PaneCustomAgentIdentity",
            Self::PaneRecentActivity { .. } => "PaneRecentActivity",
            Self::StatusScreenObserved { .. } => "StatusScreenObserved",
            Self::StatusScreenWatchesRejected { .. } => "StatusScreenWatchesRejected",
            Self::MonitoringEvents { .. } => "MonitoringEvents",
            Self::ControlWrite { .. } => "ControlWrite",
            Self::MonitoringAck { .. } => "MonitoringAck",
            Self::Polling { .. } => "Polling",
            Self::PollingEvidence { .. } => "PollingEvidence",
        }
    }
}

impl ClientRequest {
    /// The variant's name, for per-variant traffic diagnostics.
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::Attach { .. } => "Attach",
            Self::NewPane { .. } => "NewPane",
            Self::ClosePane { .. } => "ClosePane",
            Self::MoveNode { .. } => "MoveNode",
            Self::RenameNode { .. } => "RenameNode",
            Self::ResizePane { .. } => "ResizePane",
            Self::KeyInput { .. } => "KeyInput",
            Self::MouseInput { .. } => "MouseInput",
            Self::Detach { .. } => "Detach",
            Self::KillSession { .. } => "KillSession",
            Self::NewGroup { .. } => "NewGroup",
            Self::ReparentNode { .. } => "ReparentNode",
            Self::SetAutomaticPaneTitle { .. } => "SetAutomaticPaneTitle",
            Self::SetPaneFocus { .. } => "SetPaneFocus",
            Self::RestartServer { .. } => "RestartServer",
            Self::NewFolder { .. } => "NewFolder",
            Self::NewProject { .. } => "NewProject",
            Self::ChangeProjectFolder { .. } => "ChangeProjectFolder",
            Self::NewBoard { .. } => "NewBoard",
            Self::CreateSplitView { .. } => "CreateSplitView",
            Self::UpdateSoundSettings { .. } => "UpdateSoundSettings",
            Self::PreviewSound { .. } => "PreviewSound",
            Self::SchedulePaneInput { .. } => "SchedulePaneInput",
            Self::EnqueuePrompt { .. } => "EnqueuePrompt",
            Self::ClearPromptQueue { .. } => "ClearPromptQueue",
            Self::SetSessionPaneTitle { .. } => "SetSessionPaneTitle",
            Self::ApplyRestructurePlan { .. } => "ApplyRestructurePlan",
            Self::RevertLastRestructure { .. } => "RevertLastRestructure",
            Self::ApplyProjectRestructurePlan { .. } => "ApplyProjectRestructurePlan",
            Self::RevertProjectRestructure { .. } => "RevertProjectRestructure",
            Self::ResolveSessionRecovery { .. } => "ResolveSessionRecovery",
            Self::UpdateDebugLogging { .. } => "UpdateDebugLogging",
            Self::UpdateAgentDebugMenu { .. } => "UpdateAgentDebugMenu",
            Self::GetPaneDebugLog { .. } => "GetPaneDebugLog",
            Self::RecordAgentDebugEvent { .. } => "RecordAgentDebugEvent",
            Self::SetNodeBookmarked { .. } => "SetNodeBookmarked",
            Self::RecordNodeActivity { .. } => "RecordNodeActivity",
            Self::AttachInteractive { .. } => "AttachInteractive",
            Self::SetVisiblePanes { .. } => "SetVisiblePanes",
            Self::SetNodeExpanded { .. } => "SetNodeExpanded",
            Self::SetNodeLockedClosed { .. } => "SetNodeLockedClosed",
            Self::ReportLastPromptFromTranscript { .. } => "ReportLastPromptFromTranscript",
            Self::CheckPaneProgressMonitor { .. } => "CheckPaneProgressMonitor",
            Self::SetPaneProgressMonitor { .. } => "SetPaneProgressMonitor",
            Self::GetPaneProgressMonitorStatus { .. } => "GetPaneProgressMonitorStatus",
            Self::ClearPaneProgressMonitor { .. } => "ClearPaneProgressMonitor",
            Self::UpdateProgressMonitorEnabled { .. } => "UpdateProgressMonitorEnabled",
            Self::UpdateTextTriggers { .. } => "UpdateTextTriggers",
            Self::SubmitTerminalText { .. } => "SubmitTerminalText",
            Self::RegisterVoiceTextReceiver { .. } => "RegisterVoiceTextReceiver",
            Self::SubmitVoiceText { .. } => "SubmitVoiceText",
            Self::AnswerVoiceText { .. } => "AnswerVoiceText",
            Self::QueryRepoFacts { .. } => "QueryRepoFacts",
            Self::CreateAgentInWorkspace { .. } => "CreateAgentInWorkspace",
            Self::RefreshPaneGitStatus { .. } => "RefreshPaneGitStatus",
            Self::RemoveWorkspace { .. } => "RemoveWorkspace",
            Self::ClosePaneWithWorkspaceDisposition { .. } => "ClosePaneWithWorkspaceDisposition",
            Self::QueryWorkspaceInventory { .. } => "QueryWorkspaceInventory",
            Self::PruneWorkspace { .. } => "PruneWorkspace",
            Self::QueryWorkspaceCloseOffer { .. } => "QueryWorkspaceCloseOffer",
            Self::UpdateAgentDetectionSettings { .. } => "UpdateAgentDetectionSettings",
            Self::TerminatePaneProcess { .. } => "TerminatePaneProcess",
            Self::ReplacePaneWithCommand { .. } => "ReplacePaneWithCommand",
            Self::FreezePane { .. } => "FreezePane",
            Self::PreviewSoundSettings { .. } => "PreviewSoundSettings",
            Self::ApplyRecommendedProjectRestructurePlan { .. } => {
                "ApplyRecommendedProjectRestructurePlan"
            }
            Self::UserKeyInput { .. } => "UserKeyInput",
            Self::ReportAgentPromptFromTranscript { .. } => "ReportAgentPromptFromTranscript",
            Self::DiscardTerminalDelivery { .. } => "DiscardTerminalDelivery",
            Self::UnfreezePane { .. } => "UnfreezePane",
            Self::UpdateAntigravityStatusline { .. } => "UpdateAntigravityStatusline",
            Self::WaitPaneProgressMonitor { .. } => "WaitPaneProgressMonitor",
            Self::PasteTerminalText { .. } => "PasteTerminalText",
            Self::GetPaneRecapScreen { .. } => "GetPaneRecapScreen",
            Self::ApplyRecap { .. } => "ApplyRecap",
            Self::Plugin { .. } => "Plugin",
            Self::TerminalHistory { .. } => "TerminalHistory",
            Self::Resource { .. } => "Resource",
            Self::CreateCustomAgentInWorkspace { .. } => "CreateCustomAgentInWorkspace",
            Self::SetStatusScreenWatches { .. } => "SetStatusScreenWatches",
            Self::MonitoringEvents { .. } => "MonitoringEvents",
            Self::ControlWrite { .. } => "ControlWrite",
            Self::MonitoringAck { .. } => "MonitoringAck",
            Self::ReplacePaneWithCommandConfirmed { .. } => "ReplacePaneWithCommandConfirmed",
            Self::Polling { .. } => "Polling",
            Self::SubscribePollingEvidence { .. } => "SubscribePollingEvidence",
            Self::FlattenProject { .. } => "FlattenProject",
        }
    }
}

#[cfg(test)]
mod variant_name_tests {
    use super::*;

    /// `variant_name` must name the variant, which `Debug` also starts with.
    #[test]
    fn variant_names_match_debug_names() {
        let events = [
            ServerEvent::TreeSnapshot(Tree::new()),
            ServerEvent::InitialStateSyncComplete,
            ServerEvent::Error {
                message: "x".to_string(),
            },
            ServerEvent::PaneRecentActivity {
                pane_id: NodeId(1),
                revision: 2,
                age_millis: 3,
            },
        ];
        for event in events {
            let debug = format!("{event:?}");
            assert!(
                debug.starts_with(event.variant_name()),
                "{debug} vs {}",
                event.variant_name()
            );
        }
        let requests = [
            ClientRequest::Detach,
            ClientRequest::KillSession,
            ClientRequest::SetVisiblePanes {
                pane_ids: Vec::new(),
            },
        ];
        for request in requests {
            let debug = format!("{request:?}");
            assert!(debug.starts_with(request.variant_name()), "{debug}");
        }
    }
}
