//! The adaptive agent-detection loop: the timing/scheduling/backoff logic
//! that calls into `ilium-detect`'s pure `identify_agent`/`classify_activity`
//! functions for every pty-backed pane (see ARCHITECTURE.md "Poll cadence" and
//! `ilium-detect`'s module docs -- that crate deliberately owns none of
//! this loop itself).
//!
//! One task per session (not one task per pane): a single `sysinfo::System`
//! refresh serves every pane due on a given tick (see
//! `ilium_detect::refresh`'s doc comment on why refreshing once per tick
//! is the intended usage), and a single task is trivially one
//! `JoinHandle` to track and cancel at session shutdown, rather than a
//! fleet of per-pane tasks whose lifecycle would need to be individually
//! wired to pane creation/removal.

use std::time::{Duration, Instant};

use ilium_agent_debug::{
    AgentDebugContext, AgentDebugEventDraft, AgentDebugEventKind, AgentDebugField,
    AgentDebugSeverity, AgentDebugSource,
};
use ilium_agent_session::TranscriptLocator;
use ilium_core::{
    AgentActivity, AgentAvailability, AgentExitOutcome, AgentProcessKey, AgentRecovery, AgentState,
    AgentTurn, NodeId, PaneStatus,
};
use ilium_execution::{JobCost, Lane, Reservation};
use ilium_ipc::{DetectionReason, PaneDetectionEvidence, ServerEvent};
use std::sync::Arc;
use sysinfo::{Pid, System};

use tokio::task::JoinHandle;

use crate::foreground_observation::{self, ProbeRequest};
use crate::notifications::{self, PendingNotification};
use crate::pane::{
    agent_process_key, AutoAnswerAttempt, AutoAnswerPhase, ConfirmedGoalOwner, PaneResource,
};
use crate::sounds;
use crate::state::ServerState;
use ilium_pty::PtyExitCause;
use ilium_sound::NotificationEvent;

/// Minimum time between two "force an immediate recheck" requests actually
/// taking effect for the same pane. A focus transition (entering/exiting a
/// pane) or an Enter keypress each *ask* for an immediate recheck (see
/// [`force_check`]), but coalescing repeated asks within this window keeps
/// rapid focus-flicking or Enter-mashing from pinning a pane's
/// classification to run every single base tick regardless of its
/// configured poll tier.
const FORCE_CHECK_DEBOUNCE: Duration = Duration::from_secs(5);
/// How long after PTY output a slow-tier agent pane is rechecked. Gives a
/// freshly started turn time to paint its spinner and status line.
/// Ceiling on the idle check interval of a pane that holds an agent. A turn can
/// start without any screen output the wake path sees (for example a silent
/// redraw), so agent panes are never left on the full plain-shell interval.
const AGENT_IDLE_POLL_CEILING: Duration = Duration::from_secs(15);
pub(crate) const OUTPUT_WAKE_DELAY: Duration = Duration::from_secs(1);
/// Minimum spacing between output-driven wakes of one pane, so a chatty idle
/// screen costs at most one classification per window instead of one per chunk.
const OUTPUT_WAKE_MIN_SPACING: Duration = Duration::from_secs(5);
/// Focused panes retain the previous one-second classification cadence, while
/// the scheduler itself now sleeps to exact deadlines instead of polling.
const FOCUSED_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum age of one pane's process facts while it still has a live, cached
/// identity and no user-triggered recheck is pending. Visible screen
/// classification remains one-second responsive; past this age the pane's own
/// process subtree is re-read (not the whole host, see
/// [`FULL_HOST_REFRESH_INTERVAL`]).
const MAXIMUM_STABLE_SYSTEM_SNAPSHOT_AGE: Duration = Duration::from_secs(5);
/// Minimum spacing between two whole-host process scans. Forced checks (new
/// panes, Enter, focus) that arrive faster wait for this spacing instead of
/// rescanning every process on the machine several times a second.
const MINIMUM_SYSTEM_REFRESH_SPACING: Duration = Duration::from_millis(750);
/// Maximum age of the incremental process table before a whole-host refresh.
/// Between full refreshes, pane-local needs re-read only the panes' own
/// subtrees plus the host's new, exited and reused PIDs (found by one cheap
/// listing; new host processes outside every pane cost one parent read). The
/// full refresh is the safety net for what that misses, such as a process
/// reparented into a pane by a subreaper: it re-reads every host process's
/// parent, but full process details only for the panes' trees (see
/// [`refresh_process_table`]).
const FULL_HOST_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Retry delay after a failed detection tick, doubled per consecutive failure.
/// The failed batch stays due, so a fixed short delay turned one persistent
/// failure into a tight loop of host scans.
const TICK_FAILURE_BACKOFF_INITIAL: Duration = Duration::from_millis(250);
const TICK_FAILURE_BACKOFF_MAXIMUM: Duration = Duration::from_secs(8);
/// How long after launch a pane started with an explicit command keeps the
/// focused cadence while no agent has been recognised in it. See
/// [`is_awaiting_launched_agent`].
const LAUNCH_FAST_POLL_WINDOW: Duration = Duration::from_secs(60);

/// Spawns the detection loop as a single tracked task and returns its
/// handle. The loop runs until aborted (session shutdown) -- it has no
/// other exit condition, matching the lifetime of the session itself.
pub fn spawn(state: std::sync::Arc<ServerState>) -> JoinHandle<()> {
    tokio::spawn(supervise_loop(state))
}

/// Keeps the detection loop running for the life of the server.
///
/// The loop's tick classifies every due pane, and that work reaches real
/// processes through platform interfaces whose failure modes differ per OS. A
/// panic anywhere in it would otherwise end the spawned task silently: no
/// error surfaces, the process keeps running, and every pane simply stops
/// being classified for the rest of the session. That is precisely the
/// outcome this crate's error boundary exists to prevent -- one pane's
/// detection failure must never take down every pane's status updates -- and
/// it is also close to undiagnosable, because nothing is written down when it
/// happens.
///
/// The loop therefore runs in its own task, whose completion is a signal:
/// cancellation means the server is shutting down, anything else means the
/// loop died and is restarted after saying so. The inner handle aborts on
/// drop, so cancelling this supervisor cancels the loop with it rather than
/// leaving it running detached.
async fn supervise_loop(state: std::sync::Arc<ServerState>) {
    loop {
        let loop_task =
            crate::task_guard::AbortOnDropHandle::new(tokio::spawn(run_loop(Arc::clone(&state))));
        match loop_task.join().await {
            Ok(()) => return,
            Err(error) if error.is_cancelled() => return,
            Err(error) => {
                tracing::error!("agent detection loop panicked and is restarting: {error}");
                // A deterministic native failure must not respawn tasks in a
                // tight loop and starve IPC/input on the same runtime.
                tokio::time::sleep(TICK_FAILURE_BACKOFF_INITIAL).await;
            }
        }
    }
}

const PROCESS_TABLE_BYTES: usize = 128 * 1024 * 1024;
const EVIDENCE_INPUT_BYTES: usize = 192 * 1024 * 1024;
const EVIDENCE_RESULT_BYTES: usize = 64 * 1024 * 1024;
// Session discovery returns a few argv snapshots per identified agent pane.
// It runs while the 64 MiB classification evidence is still retained, so the
// two reservations together must leave room inside the 128 MiB foundation
// result budget; sizing discovery like evidence made every tick with one
// undiscovered agent fail admission (`ResultBytes`) and rescan the host.
const DISCOVERY_RESULT_BYTES: usize = 16 * 1024 * 1024;
const MAX_DUE_PANES: usize = 32;
const EVIDENCE_DEADLINE: Duration = Duration::from_secs(10);
struct CachedProcessTable {
    system: std::sync::Mutex<System>,
    /// The host's live PIDs with their instance tokens (see
    /// `ilium_platform::process_info::live_process_instances`) and parents.
    /// Diffing a new listing against it tells a refresh which PIDs are new,
    /// exited or reused, and the parents tell it which of them belong to a
    /// pane, so only those are read into `system` (see
    /// [`crate::host_process_index`]).
    host_processes: std::sync::Mutex<crate::host_process_index::HostProcessIndex>,
    /// Processes first read while younger than [`UNSETTLED_PROCESS_GRACE_SECONDS`]:
    /// their name and argv may still be the pre-`exec` copy of their parent's
    /// (see [`plan_settling`]).
    unsettled_processes: std::sync::Mutex<std::collections::HashSet<u32>>,
    // Reservation survives coordinator cancellation while any admitted job
    // still holds this cache. No cached table escapes its admission lifetime.
    _retention: Reservation,
}

impl CachedProcessTable {
    fn new(retention: Reservation) -> Self {
        let system = System::new();
        // Read the identity guard's boot time next to the table's own
        // reading, so identity start times compare equal there.
        crate::agent_identity_guard::cached_boot_time_unix_seconds();
        Self {
            system: std::sync::Mutex::new(system),
            host_processes: std::sync::Mutex::new(Default::default()),
            unsettled_processes: std::sync::Mutex::new(std::collections::HashSet::new()),
            _retention: retention,
        }
    }
}

/// What the next detection batch needs from the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SystemRefreshPlan {
    /// Every due pane may reuse its cached identity conclusion.
    Reuse,
    /// Only these panes need fresh process facts: re-read their own process
    /// subtrees plus the host's new, exited and reused PIDs.
    Scoped(Vec<NodeId>),
    /// Re-read every process on the host (the slow safety net).
    Full,
}

/// Why a due pane needs fresh process facts. Logged at debug level so the
/// refresh rate of a live server can be attributed to its cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaneRefreshReason {
    /// Agent-debug capture wants per-tick process evidence.
    Diagnostic,
    /// The pane has never been identified (or its identity was cleared).
    NoIdentity,
    /// A user-triggered recheck (Enter, focus) has not been served yet.
    UserRequest,
    /// The cached agent process has exited.
    AgentExited,
    /// The pane's process subtree has not been re-read within the stable
    /// snapshot age, bounding in-place `exec` and PID reuse.
    SubtreeAge,
}

/// One due pane's inputs to [`plan_system_refresh`].
#[derive(Clone, Debug)]
struct DuePaneRefreshFacts {
    pane_id: NodeId,
    has_identity_generation: bool,
    user_request_pending: bool,
    cached_process_id: Option<u32>,
    subtree_refreshed_at: Option<Instant>,
}

fn pane_refresh_reason(
    facts: &DuePaneRefreshFacts,
    exited_process_ids: &std::collections::HashSet<u32>,
    diagnostic: bool,
    now: Instant,
) -> Option<PaneRefreshReason> {
    if diagnostic {
        Some(PaneRefreshReason::Diagnostic)
    } else if !facts.has_identity_generation {
        Some(PaneRefreshReason::NoIdentity)
    } else if facts.user_request_pending {
        Some(PaneRefreshReason::UserRequest)
    } else if facts
        .cached_process_id
        .is_some_and(|process_id| exited_process_ids.contains(&process_id))
    {
        Some(PaneRefreshReason::AgentExited)
    } else if system_snapshot_age_requires_refresh(facts.subtree_refreshed_at, now) {
        Some(PaneRefreshReason::SubtreeAge)
    } else {
        None
    }
}

/// Decides how much of the process table the next batch must re-read.
///
/// A pane-local reason (a new pane, an Enter, an exited agent, one pane's
/// subtree reaching the age ceiling) refreshes only the panes that have it:
/// their subtrees plus the host's new/exited/reused PIDs, which keeps a
/// newly launched agent discoverable at once. The whole host is re-read only
/// when the last full refresh is older than [`FULL_HOST_REFRESH_INTERVAL`],
/// and only when some pane needs fresh facts at all.
fn plan_system_refresh(
    due_panes: &[DuePaneRefreshFacts],
    exited_process_ids: &std::collections::HashSet<u32>,
    diagnostic: bool,
    last_full_refresh_at: Option<Instant>,
    now: Instant,
) -> SystemRefreshPlan {
    let needing: Vec<NodeId> = due_panes
        .iter()
        .filter(|facts| pane_refresh_reason(facts, exited_process_ids, diagnostic, now).is_some())
        .map(|facts| facts.pane_id)
        .collect();
    if needing.is_empty() {
        SystemRefreshPlan::Reuse
    } else if last_full_refresh_at.is_none_or(|refreshed_at| {
        now.saturating_duration_since(refreshed_at) >= FULL_HOST_REFRESH_INTERVAL
    }) {
        SystemRefreshPlan::Full
    } else {
        SystemRefreshPlan::Scoped(needing)
    }
}

/// When each pane's view of the process table was last brought up to date,
/// either by a whole-host refresh or by a scoped refresh of its subtree.
/// Owned by the detection loop; a pane's cached identity is valid only for
/// the table generation recorded here for that pane.
#[derive(Clone, Debug, Default)]
struct ProcessTableFreshness {
    /// Generation of the latest refresh of either kind.
    generation: u64,
    full_generation: u64,
    last_full_refresh_at: Option<Instant>,
    /// Panes refreshed by a scoped refresh since the last full refresh.
    panes: std::collections::HashMap<NodeId, (u64, Instant)>,
}

impl ProcessTableFreshness {
    #[cfg(test)]
    fn uniform(generation: u64) -> Self {
        Self {
            generation,
            full_generation: generation,
            last_full_refresh_at: Some(Instant::now()),
            panes: std::collections::HashMap::new(),
        }
    }

    /// The table generation this pane's process facts belong to.
    fn pane_generation(&self, pane_id: NodeId) -> u64 {
        self.panes
            .get(&pane_id)
            .map_or(self.full_generation, |(generation, _)| *generation)
    }

    /// When this pane's process subtree was last re-read.
    fn subtree_refreshed_at(&self, pane_id: NodeId) -> Option<Instant> {
        self.panes
            .get(&pane_id)
            .map(|(_, refreshed_at)| *refreshed_at)
            .or(self.last_full_refresh_at)
    }

    /// Whether the latest refresh re-read this pane's subtree.
    fn pane_is_current(&self, pane_id: NodeId) -> bool {
        self.pane_generation(pane_id) == self.generation
    }

    fn record_full(&mut self, now: Instant) {
        self.generation = self.generation.saturating_add(1);
        self.full_generation = self.generation;
        self.last_full_refresh_at = Some(now);
        self.panes.clear();
    }

    fn record_scoped(&mut self, pane_ids: &[NodeId], now: Instant) {
        self.generation = self.generation.saturating_add(1);
        for pane_id in pane_ids {
            self.panes.insert(*pane_id, (self.generation, now));
        }
    }

    /// Forgets panes that no longer exist.
    fn retain_panes(&mut self, is_live: impl Fn(NodeId) -> bool) {
        self.panes.retain(|pane_id, _| is_live(*pane_id));
    }
}

fn process_table_estimated_bytes(system: &System) -> usize {
    system.processes().values().fold(
        system.processes().len().saturating_mul(4096),
        |bytes, process| {
            let command = process.cmd().iter().fold(0usize, |bytes, argument| {
                bytes.saturating_add(argument.capacity().saturating_mul(2))
            });
            bytes
                .saturating_add(process.name().len().saturating_mul(2))
                .saturating_add(command)
                .saturating_add(
                    process
                        .cwd()
                        .map_or(0, |path| path.as_os_str().len().saturating_mul(2)),
                )
                .saturating_add(
                    process
                        .exe()
                        .map_or(0, |path| path.as_os_str().len().saturating_mul(2)),
                )
        },
    )
}
fn detection_input_estimated_bytes(runtime: &crate::pane::TerminalPaneRuntime) -> usize {
    let optional = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
    let class = |value: &ilium_core::AgentClass| match value {
        ilium_core::AgentClass::Other(name) => name.capacity(),
        _ => 0,
    };
    let goal = |value: &ConfirmedGoalOwner| {
        class(&value.agent_class).saturating_add(optional(&value.evidence_line))
    };
    let mut bytes = 4096usize
        .saturating_add(optional(&runtime.session_id))
        .saturating_add(optional(&runtime.invalidated_session_id))
        .saturating_add(optional(&runtime.pending_generated_session_id));
    if let Some(value) = &runtime.session_agent_class {
        bytes = bytes.saturating_add(class(value));
    }
    if let Some(value) = &runtime.confirmed_goal_owner {
        bytes = bytes.saturating_add(goal(value));
    }
    if let Some(value) = &runtime.detection_schedule.cached_identity {
        bytes = bytes
            .saturating_add(class(&value.class))
            .saturating_add(value.process_name.capacity())
            .saturating_add(value.matched_signature.capacity());
    }
    if let Some(value) = &runtime.detection_schedule.cached_screen_classification {
        bytes = bytes
            .saturating_add(optional(&value.classification.activity_evidence_line))
            .saturating_add(optional(&value.classification.goal_evidence_line));
        if let Some(value) = &value.classification.confirmed_goal_owner {
            bytes = bytes.saturating_add(goal(value));
        }
        if let Some(value) = &value.input_goal_owner {
            bytes = bytes.saturating_add(goal(value));
        }
        if let Some((_, value)) = &value.identity {
            bytes = bytes.saturating_add(class(value));
        }
    }
    bytes = bytes.saturating_add(
        runtime
            .agent_launcher_ancestors
            .capacity()
            .saturating_mul(std::mem::size_of::<AgentProcessKey>()),
    );
    for key in &runtime.agent_launcher_ancestors {
        bytes = bytes.saturating_add(class(&key.class));
    }
    bytes.saturating_mul(4)
}
fn execution_error(error: impl std::fmt::Display) -> crate::error::ServerError {
    std::io::Error::other(format!("detection evidence execution: {error}")).into()
}

fn collect_shell_ownership<T>(
    pane_ids: Vec<NodeId>,
    observers: Vec<(NodeId, T)>,
    mut observe: impl FnMut(T) -> Option<bool>,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<Vec<(NodeId, Option<bool>)>, std::io::Error> {
    let mut observations = Vec::with_capacity(pane_ids.len());
    let mut observers = observers.into_iter().peekable();
    for pane_id in pane_ids {
        if is_cancelled() {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        let ownership = if observers
            .peek()
            .is_some_and(|(observer_pane_id, _)| *observer_pane_id == pane_id)
        {
            observers.next().and_then(|(_, observer)| observe(observer))
        } else {
            Some(false)
        };
        observations.push((pane_id, ownership));
    }
    Ok(observations)
}

async fn run_loop(state: std::sync::Arc<ServerState>) {
    let Some(owner) = state.execution.get() else {
        tracing::error!("detection requires bootstrap-owned server execution");
        return;
    };
    let execution = owner.detection.clone();
    let retention = match execution.foundation.try_reserve(
        Lane::Io,
        JobCost {
            input_bytes: PROCESS_TABLE_BYTES,
            result_bytes: 0,
        },
    ) {
        Ok(retention) => retention,
        Err(error) => {
            tracing::error!(?error, "process-table admission failed");
            return;
        }
    };
    let system = Arc::new(CachedProcessTable::new(retention));
    let mut freshness = ProcessTableFreshness::default();
    let mut last_system_refresh_at: Option<Instant> = None;
    let mut consecutive_tick_failures = 0_u32;

    loop {
        // Sleep to the exact nearest pane deadline. New panes and debounced
        // force-checks notify this loop, so an earlier deadline interrupts
        // the sleep immediately without a fixed polling granularity.
        // Register before inspecting the schedule: a pane/focus update may
        // notify while next_detection_delay is awaiting registry locks.
        let schedule_changed = state.detection_schedule_changed.notified();
        tokio::pin!(schedule_changed);
        schedule_changed.as_mut().enable();
        match next_detection_delay(&state, Instant::now()).await {
            Some(delay) if !delay.is_zero() => {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = &mut schedule_changed => continue,
                }
            }
            Some(_) => {}
            None => {
                schedule_changed.await;
                continue;
            }
        }

        let scoped_pane_ids = match plan_due_refresh(&state, &mut freshness, Instant::now()).await {
            SystemRefreshPlan::Reuse => {
                let outcome = run_due_panes(&state, &system, &freshness).await;
                back_off_after_tick(outcome, &mut consecutive_tick_failures).await;
                continue;
            }
            SystemRefreshPlan::Scoped(pane_ids) => Some(pane_ids),
            SystemRefreshPlan::Full => None,
        };

        if let Some(last_refresh_at) = last_system_refresh_at {
            let spacing_left = MINIMUM_SYSTEM_REFRESH_SPACING
                .saturating_sub(Instant::now().saturating_duration_since(last_refresh_at));
            if !spacing_left.is_zero() {
                tokio::time::sleep(spacing_left).await;
            }
        }

        // Only remembered interpreted launchers need fresh argv on platforms
        // whose ordinary snapshot caches it. Exec can change argv without a
        // new PID/birth key; keep this native read in the owned scan worker.
        // The same lock also yields the root PIDs of a scoped refresh.
        let (command_refresh_process_ids, subtree_roots, pane_roots) = {
            let panes = state.panes.read().await;
            let bytes = panes
                .values()
                .filter_map(|resource| match resource {
                    PaneResource::Terminal(runtime) => {
                        Some(detection_input_estimated_bytes(runtime))
                    }
                    _ => None,
                })
                .fold(0usize, usize::saturating_add);
            if bytes > 16 * 1024 * 1024 {
                tracing::error!("launcher refresh metadata exceeds admission");
                drop(panes);
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let mut process_ids = Vec::new();
            for resource in panes.values() {
                if let PaneResource::Terminal(runtime) = resource {
                    process_ids.extend(
                        runtime
                            .agent_launcher_ancestors
                            .iter()
                            .map(|key| Pid::from_u32(key.process_id)),
                    );
                }
            }
            process_ids.sort_unstable();
            process_ids.dedup();
            let subtree_roots = scoped_pane_ids.as_ref().map(|pane_ids| {
                pane_ids
                    .iter()
                    .filter_map(|pane_id| match panes.get(pane_id) {
                        Some(PaneResource::Terminal(runtime)) => {
                            runtime.session.process_id().map(Pid::from_u32)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            });
            // Every terminal pane's root, scoped or not: the refresh reads
            // only processes these roots reach (see `refresh_process_table`).
            let pane_roots = panes
                .values()
                .filter_map(|resource| match resource {
                    PaneResource::Terminal(runtime) => {
                        runtime.session.process_id().map(Pid::from_u32)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            (process_ids, subtree_roots, pane_roots)
        };
        let refresh_input_bytes = (64usize * 1024 * 1024).saturating_add(
            command_refresh_process_ids
                .capacity()
                .saturating_add(subtree_roots.as_ref().map_or(0, Vec::capacity))
                .saturating_add(pane_roots.capacity())
                .saturating_mul(std::mem::size_of::<Pid>()),
        );
        let process_table = Arc::clone(&system);
        let refreshed = execution
            .run(
                Lane::Io,
                JobCost {
                    input_bytes: refresh_input_bytes,
                    result_bytes: 1024,
                },
                move |_| -> Result<bool, std::io::Error> {
                    let mut system = process_table
                        .system
                        .lock()
                        .map_err(|_| std::io::Error::other("process table lock poisoned"))?;
                    let mut host_processes = process_table
                        .host_processes
                        .lock()
                        .map_err(|_| std::io::Error::other("process listing lock poisoned"))?;
                    let was_full = refresh_process_table(
                        &mut system,
                        &mut host_processes,
                        &pane_roots,
                        subtree_roots.as_deref(),
                    );
                    if !command_refresh_process_ids.is_empty() {
                        system.refresh_processes_specifics(
                            sysinfo::ProcessesToUpdate::Some(&command_refresh_process_ids),
                            true,
                            sysinfo::ProcessRefreshKind::nothing()
                                .without_tasks()
                                .with_cmd(sysinfo::UpdateKind::Always),
                        );
                    }
                    let mut unsettled = process_table
                        .unsettled_processes
                        .lock()
                        .map_err(|_| std::io::Error::other("unsettled process lock poisoned"))?;
                    settle_young_processes(&mut system, &mut unsettled);
                    if process_table_estimated_bytes(&system) > PROCESS_TABLE_BYTES {
                        *system = System::new();
                        host_processes.clear();
                        unsettled.clear();
                        return Err(std::io::Error::other(
                            "process table exceeds retained admission",
                        ));
                    }
                    Ok(was_full)
                },
            )
            .await;
        match refreshed {
            Ok(completed) => {
                let now = Instant::now();
                match (*completed.view(), &scoped_pane_ids) {
                    (false, Some(pane_ids)) => freshness.record_scoped(pane_ids, now),
                    _ => freshness.record_full(now),
                }
                last_system_refresh_at = Some(now);
            }
            Err(error) => {
                // Failed/overflowed native evidence is not an empty process
                // table: retain live classification and retry after backoff.
                // The next refresh re-reads the whole host.
                tracing::error!(%error, "detection process refresh failed");
                last_system_refresh_at = None;
                freshness.last_full_refresh_at = None;
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        }

        let outcome = run_due_panes(&state, &system, &freshness).await;
        back_off_after_tick(outcome, &mut consecutive_tick_failures).await;
    }
}

/// A process younger than this when read may still be between `fork` and
/// `exec`, so what was read can be its parent's name and argv.
const UNSETTLED_PROCESS_GRACE_SECONDS: u64 = 3;

/// What [`settle_young_processes`] must do for one refresh.
#[derive(Debug, PartialEq, Eq)]
struct SettlingPlan {
    /// Previously unsettled processes still alive: re-read their argv once.
    reread: Vec<u32>,
    /// Processes to watch at the next refresh: every live process younger
    /// than the grace period.
    next_unsettled: std::collections::HashSet<u32>,
}

/// sysinfo (Linux, 0.39) sets a process's name only when it first creates
/// the entry and, with `UpdateKind::OnlyIfNotSet`, keeps the first non-empty
/// argv. A process first read between `fork` and `exec` therefore keeps its
/// parent's name and argv for life, and a shell forking `claude` could be
/// missed. Reading argv again once the process is a few seconds old repairs
/// argv (matching falls back to `argv[0]`); only processes first seen young
/// are touched, never the whole host. `processes` is `(pid, start_time_unix)`.
fn plan_settling(
    previous: &std::collections::HashSet<u32>,
    processes: impl Iterator<Item = (u32, u64)>,
    now_unix_seconds: u64,
) -> SettlingPlan {
    let mut reread = Vec::new();
    let mut next_unsettled = std::collections::HashSet::new();
    for (process_id, start_time) in processes {
        if previous.contains(&process_id) {
            reread.push(process_id);
        }
        if now_unix_seconds.saturating_sub(start_time) < UNSETTLED_PROCESS_GRACE_SECONDS {
            next_unsettled.insert(process_id);
        }
    }
    reread.sort_unstable();
    SettlingPlan {
        reread,
        next_unsettled,
    }
}

fn settle_young_processes(system: &mut System, unsettled: &mut std::collections::HashSet<u32>) {
    let now_unix_seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let plan = plan_settling(
        unsettled,
        system
            .processes()
            .iter()
            .map(|(pid, process)| (pid.as_u32(), process.start_time())),
        now_unix_seconds,
    );
    if !plan.reread.is_empty() {
        let process_ids: Vec<Pid> = plan.reread.iter().copied().map(Pid::from_u32).collect();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&process_ids),
            true,
            sysinfo::ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(sysinfo::UpdateKind::Always),
        );
    }
    *unsettled = plan.next_unsettled;
}

/// Brings the process table up to date and returns true for a full refresh.
///
/// With a platform listing (Linux), the table holds only what agent
/// identification can reach: the processes `pane_roots` reach through parent
/// links (see [`crate::host_process_index`]). Every other host process costs
/// one `stat` read for its parent when first listed (or on a full refresh),
/// never a sysinfo read of its `status` and `cmdline`.
///
/// - Scoped (`scoped_roots` given): parents are read for new and reused PIDs
///   only; sysinfo re-reads the scoped roots' subtrees, new pane processes,
///   reused and exited table PIDs, and any pane process the table lacks.
/// - Full (`scoped_roots` is `None`): parents are re-read for every listed
///   PID (repairing reparenting, for example into a pane by a subreaper),
///   then sysinfo re-reads the whole table plus every pane process.
///
/// Without a listing, every host process is re-read through sysinfo.
fn refresh_process_table(
    system: &mut System,
    host_processes: &mut crate::host_process_index::HostProcessIndex,
    pane_roots: &[Pid],
    scoped_roots: Option<&[Pid]>,
) -> bool {
    // List before reading: a process born after the listing is either
    // already in the table or found by the next listing, never lost.
    let Some(listing) = ilium_platform::process_info::live_process_instances() else {
        ilium_detect::refresh(system);
        host_processes.clear();
        return true;
    };
    let full = scoped_roots.is_none();
    let reads: Vec<(u32, ilium_platform::process_facts::ProcessParentRead)> = host_processes
        .processes_to_read(&listing, full)
        .into_iter()
        .map(|process_id| {
            (
                process_id,
                ilium_platform::process_facts::read_process_parent(process_id),
            )
        })
        .collect();
    let update = host_processes.apply_listing(&listing, reads);
    let subtree: Vec<u32> = scoped_roots.map_or_else(Vec::new, |roots| {
        let index = ilium_detect::ProcessChildrenIndex::build(system);
        ilium_detect::process_subtree(&index, roots)
            .into_iter()
            .map(|pid| pid.as_u32())
            .collect()
    });
    let pane_roots: Vec<u32> = pane_roots.iter().map(|pid| pid.as_u32()).collect();
    let process_ids: Vec<Pid> = host_processes
        .plan_table_refresh(
            &update,
            system.processes().keys().map(|pid| pid.as_u32()),
            &pane_roots,
            subtree,
        )
        .into_iter()
        .map(Pid::from_u32)
        .collect();
    ilium_detect::refresh_processes(system, &process_ids);
    for process_id in &process_ids {
        if let Some(process) = system.process(*process_id) {
            host_processes.record_parent(
                process_id.as_u32(),
                process.parent().map_or(0, |parent| parent.as_u32()),
            );
        }
    }
    full
}

/// Plans the next batch's process-table refresh from the same oldest-first
/// due batch [`run_due_panes`] will classify (see [`plan_system_refresh`]).
///
/// A stable agent process does not need to be rediscovered merely because its
/// terminal repainted. The cheap cross-platform liveness probe catches exits;
/// user-triggered checks catch a newly launched command immediately; and the
/// per-pane age ceiling still catches an in-place `exec` or unusual
/// process-tree change that preserves the cached PID.
async fn plan_due_refresh(
    state: &ServerState,
    freshness: &mut ProcessTableFreshness,
    now: Instant,
) -> SystemRefreshPlan {
    let diagnostic = crate::agent_debug::is_any_debug_sink_enabled(state);
    let due_panes: Vec<DuePaneRefreshFacts> = {
        let panes = state.panes.read().await;
        freshness
            .retain_panes(|pane_id| matches!(panes.get(&pane_id), Some(PaneResource::Terminal(_))));
        select_due_pane_ids(
            panes
                .iter()
                .filter_map(|(pane_id, resource)| match resource {
                    PaneResource::Terminal(runtime) => {
                        Some((runtime.detection_schedule.next_due, *pane_id))
                    }
                    PaneResource::Editor { .. } | PaneResource::Unrestored(_) => None,
                }),
            now,
            MAX_DUE_PANES,
        )
        .into_iter()
        .filter_map(|pane_id| {
            let Some(PaneResource::Terminal(runtime)) = panes.get(&pane_id) else {
                return None;
            };
            let schedule = &runtime.detection_schedule;
            Some(DuePaneRefreshFacts {
                pane_id,
                has_identity_generation: schedule.identity_system_generation.is_some(),
                user_request_pending: schedule
                    .cached_screen_classification
                    .as_ref()
                    .is_none_or(|cache| cache.request_generation != schedule.request_generation),
                cached_process_id: schedule
                    .cached_identity
                    .as_ref()
                    .map(|identity| identity.pid),
                subtree_refreshed_at: freshness.subtree_refreshed_at(pane_id),
            })
        })
        .collect()
    };
    if due_panes.is_empty() {
        return SystemRefreshPlan::Reuse;
    }

    // Liveness is one signal-0 syscall per cached agent. Panes that already
    // need fresh facts for another reason are not probed.
    let no_exits = std::collections::HashSet::new();
    let probe: Vec<u32> = due_panes
        .iter()
        .filter(|facts| pane_refresh_reason(facts, &no_exits, diagnostic, now).is_none())
        .filter_map(|facts| facts.cached_process_id)
        .collect();
    let exited_process_ids = if probe.is_empty() {
        no_exits
    } else {
        probe_exited_processes(state, probe).await
    };

    let plan = plan_system_refresh(
        &due_panes,
        &exited_process_ids,
        diagnostic,
        freshness.last_full_refresh_at,
        now,
    );
    if plan != SystemRefreshPlan::Reuse && tracing::enabled!(tracing::Level::DEBUG) {
        let mut reasons: std::collections::BTreeMap<String, usize> = Default::default();
        for facts in &due_panes {
            if let Some(reason) = pane_refresh_reason(facts, &exited_process_ids, diagnostic, now) {
                *reasons.entry(format!("{reason:?}")).or_default() += 1;
            }
        }
        tracing::debug!(?plan, ?reasons, "detection process-table refresh planned");
    }
    plan
}

/// The subset of `process_ids` that are no longer running. An unavailable
/// probe reports every PID as exited, which forces fresh process facts
/// rather than trusting a cache it could not check.
async fn probe_exited_processes(
    state: &ServerState,
    process_ids: Vec<u32>,
) -> std::collections::HashSet<u32> {
    let Some(owner) = state.execution.get() else {
        return process_ids.into_iter().collect();
    };
    let fallback: std::collections::HashSet<u32> = process_ids.iter().copied().collect();
    match owner
        .detection
        .run(
            Lane::Io,
            JobCost {
                input_bytes: process_ids
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>())
                    .max(8192),
                result_bytes: process_ids
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>())
                    .max(64),
            },
            move |_| -> Result<Vec<u32>, std::io::Error> {
                Ok(process_ids
                    .into_iter()
                    .filter(|process_id| !ilium_platform::process_control::is_running(*process_id))
                    .collect())
            },
        )
        .await
    {
        Ok(exited) => exited.view().iter().copied().collect(),
        Err(_) => fallback,
    }
}

async fn back_off_after_tick(
    outcome: Result<(), crate::error::ServerError>,
    consecutive_failures: &mut u32,
) {
    match outcome {
        Ok(()) => *consecutive_failures = 0,
        Err(error) => {
            *consecutive_failures = consecutive_failures.saturating_add(1);
            let delay = tick_failure_backoff(*consecutive_failures);
            tracing::error!(
                consecutive_failures = *consecutive_failures,
                retry_in_ms = delay.as_millis() as u64,
                "detection loop: tick failed: {error}"
            );
            tokio::time::sleep(delay).await;
        }
    }
}

/// The panes whose deadline has passed, oldest deadline first (pane ID breaks
/// ties), capped at one detection batch.
fn select_due_pane_ids(
    schedules: impl Iterator<Item = (Instant, NodeId)>,
    now: Instant,
    batch_limit: usize,
) -> Vec<NodeId> {
    let mut due: Vec<(Instant, NodeId)> =
        schedules.filter(|(next_due, _)| *next_due <= now).collect();
    due.sort_unstable_by_key(|(next_due, pane_id)| (*next_due, pane_id.0));
    due.truncate(batch_limit);
    due.into_iter().map(|(_, pane_id)| pane_id).collect()
}

fn tick_failure_backoff(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    TICK_FAILURE_BACKOFF_INITIAL
        .saturating_mul(1_u32 << doublings)
        .min(TICK_FAILURE_BACKOFF_MAXIMUM)
}

fn system_snapshot_age_requires_refresh(last_refresh_at: Option<Instant>, now: Instant) -> bool {
    last_refresh_at.is_none_or(|last_refresh_at| {
        now.saturating_duration_since(last_refresh_at) >= MAXIMUM_STABLE_SYSTEM_SNAPSHOT_AGE
    })
}

/// Returns a cached identity conclusion only when it belongs to this exact
/// process-table generation. The outer `Option` distinguishes a cached
/// `PlainShell` conclusion from a cache miss.
fn cached_identity_for_generation(
    cached_generation: Option<u64>,
    current_generation: u64,
    cached_identity: &Option<ilium_detect::AgentIdentity>,
) -> Option<Option<ilium_detect::AgentIdentity>> {
    (cached_generation == Some(current_generation)).then(|| cached_identity.clone())
}

/// Returns the exact wait until the nearest terminal detection deadline.
/// `None` means no terminal panes exist, so the loop can park on its notify.
async fn next_detection_delay(state: &ServerState, now: Instant) -> Option<Duration> {
    let panes = state.panes.read().await;
    minimum_detection_delay(
        panes.values().filter_map(|resource| match resource {
            PaneResource::Terminal(runtime) => Some(runtime.detection_schedule.next_due),
            PaneResource::Editor { .. } | PaneResource::Unrestored(_) => None,
        }),
        now,
    )
}

/// Selects the nearest deadline without imposing any polling quantum.
fn minimum_detection_delay(
    deadlines: impl Iterator<Item = Instant>,
    now: Instant,
) -> Option<Duration> {
    deadlines
        .map(|deadline| deadline.saturating_duration_since(now))
        .min()
}

/// Separates uniquely owned IDs from legacy/corrupt duplicate claims. A
/// duplicate has no defensible owner, so every claimant must be invalidated
/// instead of preserving whichever pane happened to appear first in a hash
/// map's iteration order.
fn partition_session_claims(
    claims: impl IntoIterator<Item = (String, NodeId)>,
) -> (
    std::collections::HashMap<String, NodeId>,
    std::collections::HashSet<String>,
) {
    let mut unique_claims = std::collections::HashMap::new();
    let mut ambiguous_session_ids = std::collections::HashSet::new();
    for (session_id, pane_id) in claims {
        if unique_claims.insert(session_id.clone(), pane_id).is_some() {
            ambiguous_session_ids.insert(session_id);
        }
    }
    for session_id in &ambiguous_session_ids {
        unique_claims.remove(session_id);
    }
    (unique_claims, ambiguous_session_ids)
}

/// Checks and (if due) reschedules every terminal pane, updating the tree
/// and broadcasting a `PaneStatusChanged` event for any pane whose status
/// changed. A single pane's classification failure never stops the others
/// from being checked (see the per-pane `catch_unwind`-free error
/// handling below -- there is nothing fallible left once
/// `identify_agent`/`classify_activity` are called, both are pure and
/// infallible, so this loop's only real failure mode is a lock/task
/// issue, not a per-pane one; the structure is still one pane at a time so
/// a future fallible step here stays isolated per pane).
///
/// A `Working -> Done` transition (see
/// `notifications::is_finished_transition`) queues a desktop notification,
/// but the notification itself is only sent after the `tree`/`panes` locks
/// below are dropped -- a slow or unavailable notification daemon must
/// never hold up an attached client's tree access.
///
/// Structured in three phases so the expensive part -- classification --
/// never runs while `tree`/`panes` are write-locked. Every attached
/// client's keystrokes (`ipc::handlers::handle_key_input`) need that same
/// `tree` + `panes` write-lock pair for every pane on every keystroke; if
/// classification (an `identify_agent_with_extra` process-tree walk per
/// due pane, potentially over many due panes at once) ran inside that
/// lock, it would stall every keystroke to every pane in the session for
/// the whole tick:
///
/// 1. Snapshot the (cheap, read-only) per-pane inputs classification
///    needs -- `shell_pid` and a `screen_text` dump -- under a brief
///    `panes` *read* lock, for panes whose `next_due` has passed.
/// 2. Classify every snapshotted pane against `system` with no lock held
///    at all (`identify_agent_with_extra`/`classify_activity` are pure
///    given their inputs).
/// 3. Take `tree`+`panes` *write* locks once, briefly, only to apply the
///    already-computed results (tree status update, schedule/tracker
///    updates, notification queuing, broadcast) -- the part that actually
///    needs mutable access.
struct PendingAutoAnswer {
    pane_id: NodeId,
    input: ilium_pty::PtyInput,
    input_gate: Arc<tokio::sync::Mutex<()>>,
    attempt: AutoAnswerAttempt,
    settings_revision: u64,
}

/// The pane owns this task. Admission is the only action under a registry
/// read lock; actual delivery may wait for backpressure without blocking a
/// detection tick, another pane, or the Tokio executor.
async fn deliver_auto_answer(state: Arc<ServerState>, pending: PendingAutoAnswer) {
    let _input_guard = pending.input_gate.lock().await;
    let (probe_request, preflight_cancel_generation) = {
        let panes = state.panes.read().await;
        let Some(PaneResource::Terminal(runtime)) = panes.get(&pending.pane_id) else {
            return;
        };
        if !Arc::ptr_eq(&pending.input_gate, &runtime.input_gate)
            || !runtime.session.input_handle().same_session(&pending.input)
            || runtime.auto_answer_attempt.as_ref() != Some(&pending.attempt)
        {
            return;
        }
        let input_cancel_generation = *runtime.agent_input_cancel.borrow();
        (ProbeRequest::for_runtime(runtime), input_cancel_generation)
    };
    let probe_observation = foreground_observation::observe(&state, probe_request)
        .await
        .ok();
    // Reacquire settings/tree/panes after native work. Input is admitted only
    // after every current owner, screen, and cancellation fence still agrees.
    let admission = {
        let settings = state.agent_detection_settings.read().await;
        if settings.revision != pending.settings_revision
            || !settings.detection.auto_answer_interstitial_prompts
        {
            None
        } else {
            let tree = state.tree.read().await;
            let panes = state.panes.read().await;
            match (tree.get(pending.pane_id), panes.get(&pending.pane_id)) {
                (Some(node), Some(PaneResource::Terminal(runtime))) => {
                    let status = match &node.kind {
                        ilium_core::NodeKind::Pane { status, .. } => Some(status),
                        _ => None,
                    };
                    if !matches!(pending.input.status(), ilium_pty::OwnerStatus::Running)
                        || !Arc::ptr_eq(&pending.input_gate, &runtime.input_gate)
                        || !runtime.session.input_handle().same_session(&pending.input)
                        || runtime.auto_answer_attempt.as_ref() != Some(&pending.attempt)
                        || *runtime.agent_input_cancel.borrow() != preflight_cancel_generation
                        || runtime.detection_schedule.cached_identity.as_ref()
                            != Some(&pending.attempt.identity)
                        || status.is_none_or(|status| {
                            runtime
                                .automated_agent_input_rejection(status, probe_observation.as_ref())
                                .is_some()
                        })
                        || !runtime.session.try_screen_snapshot().is_some_and(|screen| {
                            ilium_detect::interstitial_prompt_response(
                                &pending.attempt.identity.class,
                                &screen.text,
                            ) == Some(pending.attempt.key)
                        })
                    {
                        None
                    } else {
                        Some((
                            pending.input.write(pending.attempt.key.as_bytes()),
                            runtime.agent_input_cancel.subscribe(),
                        ))
                    }
                }
                _ => None,
            }
        }
    };
    let Some((admitted, mut cancel_automated)) = admission else {
        let mut panes = state.panes.write().await;
        if let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pending.pane_id) {
            if runtime.session.input_handle().same_session(&pending.input) {
                if let Some(attempt) = runtime.auto_answer_attempt.as_mut() {
                    if *attempt == pending.attempt {
                        attempt.phase = AutoAnswerPhase::Suppressed;
                    }
                }
            }
        }
        return;
    };
    let result = match admitted {
        Ok(receipt) => tokio::select! {
            biased;
            result = receipt.wait() => Some(result.map(|_| ())),
            _ = cancel_automated.changed() => None,
        },
        Err(error) => Some(Err(error)),
    };
    let Some(result) = result else {
        // The dropped receipt requests owner cancellation. Delivery may have
        // been partial; suppress retries for this attempt.
        let mut panes = state.panes.write().await;
        if let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pending.pane_id) {
            if runtime.session.input_handle().same_session(&pending.input) {
                if let Some(attempt) = runtime.auto_answer_attempt.as_mut() {
                    if *attempt == pending.attempt {
                        attempt.phase = AutoAnswerPhase::Suppressed;
                    }
                }
            }
        }
        return;
    };
    let settings_valid = {
        let settings = state.agent_detection_settings.read().await;
        settings.revision == pending.settings_revision
            && settings.detection.auto_answer_interstitial_prompts
    };
    let postwrite_request = {
        let panes = state.panes.read().await;
        match panes.get(&pending.pane_id) {
            Some(PaneResource::Terminal(runtime))
                if runtime.session.input_handle().same_session(&pending.input)
                    && runtime.auto_answer_attempt.as_ref() == Some(&pending.attempt) =>
            {
                Some(ProbeRequest::for_runtime(runtime))
            }
            _ => None,
        }
    };
    let postwrite_observation = if let Some(request) = postwrite_request {
        foreground_observation::observe(&state, request).await.ok()
    } else {
        None
    };
    let mut panes = state.panes.write().await;
    let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pending.pane_id) else {
        return;
    };
    if !runtime.session.input_handle().same_session(&pending.input)
        || runtime.auto_answer_attempt.as_ref() != Some(&pending.attempt)
    {
        return;
    }
    let context_valid = settings_valid
        && runtime.agent_input_available
        && *runtime.agent_input_cancel.borrow() == preflight_cancel_generation
        && postwrite_observation.as_ref().is_some_and(|observed| {
            observed.current_agent_identity(runtime)
                && (observed.shell_owns_terminal() == Some(false)
                    || !matches!(&runtime.origin, crate::pane::TerminalOrigin::PlainShell))
        })
        && matches!(pending.input.status(), ilium_pty::OwnerStatus::Running)
        && runtime.detection_schedule.cached_identity.as_ref() == Some(&pending.attempt.identity)
        && runtime.session.try_screen_snapshot().is_some_and(|screen| {
            ilium_detect::interstitial_prompt_response(
                &pending.attempt.identity.class,
                &screen.text,
            ) == Some(pending.attempt.key)
        });
    let phase = auto_answer_completion_phase(&result, pending.attempt.attempts, context_valid);
    if let Some(attempt) = runtime.auto_answer_attempt.as_mut() {
        attempt.phase = phase;
    }
    match result {
        Ok(()) => {
            tracing::info!(pane_id = ?pending.pane_id, agent_pid = pending.attempt.identity.pid,
            key = pending.attempt.key, "auto-answered interstitial prompt")
        }
        Err(error) => tracing::warn!(pane_id = ?pending.pane_id, %error, ?phase,
            "auto-answer delivery failed; replay policy applied"),
    }
}

fn auto_answer_completion_phase(
    result: &Result<(), ilium_pty::DeliveryError>,
    attempts: u8,
    context_valid: bool,
) -> AutoAnswerPhase {
    match result {
        Ok(()) => AutoAnswerPhase::Delivered,
        Err(error) if error.proves_zero_delivery() && attempts < 2 && context_valid => {
            AutoAnswerPhase::RetryableZero
        }
        Err(_) => AutoAnswerPhase::Suppressed,
    }
}

async fn run_due_panes(
    state: &Arc<ServerState>,
    system: &Arc<CachedProcessTable>,
    freshness: &ProcessTableFreshness,
) -> Result<(), crate::error::ServerError> {
    run_due_panes_with_hook(state, system, freshness, || {}).await
}
async fn run_due_panes_with_hook(
    state: &Arc<ServerState>,
    system: &Arc<CachedProcessTable>,
    freshness: &ProcessTableFreshness,
    before_evidence: impl FnOnce() + Send + 'static,
) -> Result<(), crate::error::ServerError> {
    let execution = state
        .execution
        .get()
        .ok_or_else(|| execution_error("server bank not started"))?
        .detection
        .clone();
    let notification_execution = state
        .execution
        .get()
        .ok_or_else(|| execution_error("server bank not started"))?
        .client
        .clone();
    // Reserve before cloning classification inputs or formatting screens.
    let reservation = execution
        .foundation
        .try_reserve(
            Lane::Cpu,
            JobCost {
                input_bytes: EVIDENCE_INPUT_BYTES,
                result_bytes: EVIDENCE_RESULT_BYTES,
            },
        )
        .map_err(|error| execution_error(format!("{error:?}")))?;
    // Foreground ownership can require native OS inspection (ToolHelp on
    // Windows), so admit it before collecting the observer handles and run it
    // on the I/O bank rather than inside process-tree classification.
    let shell_reservation = execution
        .foundation
        .try_reserve(
            Lane::Io,
            JobCost {
                input_bytes: MAX_DUE_PANES.saturating_mul(
                    std::mem::size_of::<ilium_pty::PtyShellObserver>()
                        .saturating_add(std::mem::size_of::<NodeId>()),
                ),
                result_bytes: MAX_DUE_PANES
                    .saturating_mul(std::mem::size_of::<(NodeId, Option<bool>)>()),
            },
        )
        .map_err(|error| execution_error(format!("{error:?}")))?;
    let now = Instant::now();

    /// One due pane's classification inputs, snapshotted under a brief
    /// `panes` read lock (phase 1) so phase 2's actual classification can
    /// run with no lock held at all.
    struct DuePane {
        pane_id: NodeId,
        input: ilium_pty::PtyInput,
        agent_generation: u64,
        title_generation: u64,
        shell_pid: Option<u32>,
        shell_birth_identity: Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
        shell_was_plain: bool,
        shell_observer: Option<ilium_pty::PtyShellObserver>,
        screen_generation: u64,
        request_generation: u64,
        confirmed_goal_owner: Option<ConfirmedGoalOwner>,
        session_id: Option<String>,
        session_agent_class: Option<ilium_core::AgentClass>,
        is_session_identity_invalidated: bool,
        invalidated_session_id: Option<String>,
        session_process_id: Option<u32>,
        session_process_started_at_unix_seconds: Option<u64>,
        session_process_identity_inode: Option<u64>,
        claude_session_recheck_due: bool,
        session_process_identity: Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
        pending_generated_session_id: Option<String>,
        identity_system_generation: Option<u64>,
        /// The process-table generation this pane's facts belong to, and
        /// whether the latest refresh re-read this pane's subtree.
        table_generation: u64,
        table_is_current: bool,
        agent_launcher_ancestors: Vec<AgentProcessKey>,
        cached_identity: Option<ilium_detect::AgentIdentity>,
        cached_screen_classification: Option<ScreenClassificationCache>,
    }

    // Phase 1: snapshot inputs under a read lock only. Also collects every
    // terminal pane's *already-known* session ID (not just due panes' --
    // an idle pane not due this tick still needs to keep excluding its
    // claimed transcript from another due pane's admissible candidates), the
    // starting point for `claimed_session_ids` phase 2 mutates as it
    // resolves each due pane in turn.
    let (mut due_panes, claimed_session_ids, ambiguous_session_ids): (
        Vec<DuePane>,
        std::collections::HashMap<String, NodeId>,
        std::collections::HashSet<String>,
    ) = {
        let panes = state.panes.read().await;
        let input_bytes = panes
            .values()
            .filter_map(|resource| match resource {
                PaneResource::Terminal(runtime) => Some(detection_input_estimated_bytes(runtime)),
                _ => None,
            })
            .fold(0usize, usize::saturating_add);
        if input_bytes > 16 * 1024 * 1024 {
            return Err(execution_error("pane detection metadata exceeds admission"));
        }
        let (claimed_session_ids, ambiguous_session_ids) =
            partition_session_claims(panes.iter().filter_map(|(pane_id, resource)| {
                match resource {
                    PaneResource::Terminal(runtime)
                        if !runtime.is_session_identity_invalidated
                            && runtime.verified_agent_exit.is_none() =>
                    {
                        runtime
                            .session_id
                            .as_ref()
                            .map(|session_id| (session_id.clone(), *pane_id))
                    }
                    PaneResource::Terminal(_)
                    | PaneResource::Editor { .. }
                    | PaneResource::Unrestored(_) => None,
                }
            }));
        // Select the batch by deadline, oldest first, before building any
        // per-pane inputs. Selecting by pane ID made the newest panes wait
        // until every lower ID went quiet once more than a batch was due.
        let due_pane_ids = select_due_pane_ids(
            panes
                .iter()
                .filter_map(|(pane_id, resource)| match resource {
                    PaneResource::Terminal(runtime) => {
                        Some((runtime.detection_schedule.next_due, *pane_id))
                    }
                    PaneResource::Editor { .. } | PaneResource::Unrestored(_) => None,
                }),
            now,
            MAX_DUE_PANES,
        );
        let mut due_panes = Vec::with_capacity(due_pane_ids.len());
        for pane_id in due_pane_ids {
            let Some(PaneResource::Terminal(runtime)) = panes.get(&pane_id) else {
                continue;
            };
            let shell_observer = matches!(&runtime.origin, crate::pane::TerminalOrigin::PlainShell)
                .then(|| runtime.session.shell_observer());
            due_panes.push(DuePane {
                pane_id,
                input: runtime.session.input_handle(),
                agent_generation: runtime.agent_generation,
                title_generation: runtime.title_generation,
                shell_pid: runtime.session.process_id(),
                shell_birth_identity: runtime.session.process_birth_identity(),
                shell_was_plain: shell_observer.is_some(),
                shell_observer,
                screen_generation: runtime.session.screen_generation(),
                request_generation: runtime.detection_schedule.request_generation,
                confirmed_goal_owner: runtime.confirmed_goal_owner.clone(),
                session_id: runtime.session_id.clone(),
                session_agent_class: runtime.session_agent_class.clone(),
                is_session_identity_invalidated: runtime.is_session_identity_invalidated,
                invalidated_session_id: runtime.invalidated_session_id.clone(),
                session_process_id: runtime.session_process_id,
                session_process_started_at_unix_seconds: runtime
                    .session_process_started_at_unix_seconds,
                session_process_identity_inode: runtime.session_process_identity_inode,
                claude_session_recheck_due: now >= runtime.next_claude_session_recheck,
                session_process_identity: runtime.session_process_identity.clone(),
                pending_generated_session_id: runtime.pending_generated_session_id.clone(),
                identity_system_generation: runtime.detection_schedule.identity_system_generation,
                table_generation: freshness.pane_generation(pane_id),
                table_is_current: freshness.pane_is_current(pane_id),
                agent_launcher_ancestors: runtime.agent_launcher_ancestors.clone(),
                cached_identity: runtime.detection_schedule.cached_identity.clone(),
                cached_screen_classification: runtime
                    .detection_schedule
                    .cached_screen_classification
                    .clone(),
            });
        }
        // Later phases resolve session claims in pane-ID order.
        due_panes.sort_by_key(|pane| pane.pane_id.0);
        (due_panes, claimed_session_ids, ambiguous_session_ids)
    };

    if due_panes.is_empty() {
        return Ok(());
    }

    let evidence_deadline = tokio::time::Instant::now() + EVIDENCE_DEADLINE;
    let attempted_panes: Vec<_> = due_panes
        .iter()
        .map(|pane| (pane.pane_id, pane.request_generation, pane.agent_generation))
        .collect();
    let shell_observers: Vec<_> = due_panes
        .iter_mut()
        .filter_map(|pane| {
            pane.shell_observer
                .take()
                .map(|observer| (pane.pane_id, observer))
        })
        .collect();
    let shell_pane_ids: Vec<_> = due_panes.iter().map(|pane| pane.pane_id).collect();
    let shell_evidence = tokio::time::timeout_at(
        evidence_deadline,
        execution.run_reserved(
            shell_reservation,
            move |context: ilium_execution::JobContext| {
                collect_shell_ownership(
                    shell_pane_ids,
                    shell_observers,
                    |observer| observer.shell_owns_terminal(),
                    || context.stop_requested(),
                )
            },
        ),
    )
    .await
    .map_err(|_| execution_error("shell ownership observation deadline expired"))?
    .map_err(execution_error)?;
    let shell_ownership: std::collections::HashMap<NodeId, Option<bool>> =
        shell_evidence.view().iter().copied().collect();
    let mut pane_cwds: std::collections::HashMap<NodeId, std::path::PathBuf> = {
        let tree = state.tree.read().await;
        due_panes
            .iter()
            .filter_map(|pane| {
                tree.pane_cwd(pane.pane_id)
                    .map(|path| (pane.pane_id, path.to_path_buf()))
            })
            .collect()
    };

    #[derive(Clone)]
    struct ClassifiedPane {
        pane_id: NodeId,
        input: ilium_pty::PtyInput,
        agent_generation: u64,
        title_generation: u64,
        captured_session_id: Option<String>,
        agent_launcher_ancestors: Vec<AgentProcessKey>,
        status: PaneStatus,
        identity: Option<ilium_detect::AgentIdentity>,
        screen_generation: u64,
        observed_at_unix_millis: u64,
        request_generation: u64,
        confirmed_goal_owner: Option<ConfirmedGoalOwner>,
        is_fresh_agent_screen: bool,
        is_session_identity_invalidated: bool,
        invalidated_session_id: Option<String>,
        session_process_id: Option<u32>,
        session_process_started_at_unix_seconds: Option<u64>,
        session_process_identity_inode: Option<u64>,
        session_process_identity: Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
        session_identity_changed: bool,
        claude_session_recheck: bool,
        session_agent_class: Option<ilium_core::AgentClass>,
        pending_generated_session_id: Option<String>,
        needs_session_discovery: bool,
        /// Generation to record for this identity conclusion. `None` keeps a
        /// never-identified pane flagged for a refresh of its own subtree
        /// when this batch had to identify it from facts not refreshed for it.
        identity_table_generation: Option<u64>,
        shell_pid: Option<u32>,
        shell_birth_identity: Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
        shell_was_plain: bool,
        shell_ownership: Option<bool>,
        activity_evidence: Option<ilium_detect::ActivityEvidence>,
        activity_evidence_line: Option<String>,
        goal_evidence: Option<ilium_detect::GoalEvidence>,
        goal_evidence_line: Option<String>,
        goal_evidence_rule: Option<ilium_detect::GoalEvidenceRule>,
        goal_evidence_pattern: Option<&'static str>,
        goal_was_retained: bool,
        /// Key to auto-send if this tick's screen shows a known one-time
        /// interstitial dialog (see `ilium_detect::interstitial_prompt_response`),
        /// carried through from phase 2 since `screen_snapshot.text` itself
        /// isn't retained on `ClassifiedPane`.
        interstitial_prompt_response: Option<&'static str>,
        screen_classification_cache: ScreenClassificationCache,
    }

    let evidence_state = Arc::clone(state);
    let process_table = Arc::clone(system);
    let handle = tokio::runtime::Handle::current();
    let evidence = tokio::time::timeout_at(
        evidence_deadline,
        execution.run_reserved(
            reservation,
            move |context: ilium_execution::JobContext| -> Result<_, std::io::Error> {
                before_evidence();
                let system = process_table
                    .system
                    .lock()
                    .map_err(|_| std::io::Error::other("process table lock poisoned"))?;
                let children_index = ilium_detect::ProcessChildrenIndex::build(&system);
                let state = evidence_state;
                let stop = context.stop_token();
                handle.block_on(async move {
                    let (detection_settings_revision, detection_config, custom_signatures) = {
                        let settings = state.agent_detection_settings.read().await;
                        let bytes =
                            settings.custom_signatures.iter().fold(
                                settings.custom_signatures.capacity().saturating_mul(
                                    std::mem::size_of::<ilium_detect::AgentSignature>(),
                                ),
                                |bytes, signature| {
                                    bytes.saturating_add(
                                        signature.name_substring.len().saturating_mul(2),
                                    )
                                },
                            );
                        if bytes > 16 * 1024 * 1024 {
                            return Err(std::io::Error::other(
                                "detection signature settings exceed evidence admission",
                            ));
                        }
                        (
                            settings.revision,
                            settings.detection,
                            settings.custom_signatures.clone(),
                        )
                    };

                    // Phase 2a: identify process trees with no lock held. Screen contents
                    // are not captured until identity succeeds, so ordinary shell panes do
                    // not allocate a full vt100 text snapshot on every slow-tier check.
                    struct IdentifiedPane {
                        due: DuePane,
                        agent_launcher_ancestors: Vec<AgentProcessKey>,
                        identity: Option<ilium_detect::AgentIdentity>,
                        cached_screen_classification: Option<ScreenClassificationCache>,
                    }
                    let identified_panes: Vec<IdentifiedPane> = due_panes
                        .into_iter()
                        .map(|due| {
                            let mut agent_launcher_ancestors =
                                ilium_detect::retain_current_agent_launchers(
                                    &system,
                                    &due.agent_launcher_ancestors,
                                );
                            // Changing exclusions invalidates an otherwise generation-matched
                            // identity cache; ordinary panes retain their existing fast path.
                            let cached = if agent_launcher_ancestors.is_empty()
                                && due.agent_launcher_ancestors.is_empty()
                            {
                                cached_identity_for_generation(
                                    due.identity_system_generation,
                                    due.table_generation,
                                    &due.cached_identity,
                                )
                            } else {
                                None
                            };
                            let identity = cached.unwrap_or_else(|| {
                                due.shell_pid.and_then(|shell_pid| {
                                    ilium_detect::identify_agent_with_extra_excluding(
                                        &system,
                                        Pid::from_u32(shell_pid),
                                        &children_index,
                                        &custom_signatures,
                                        &agent_launcher_ancestors,
                                    )
                                })
                            });
                            if let (Some(root), Some(owner)) = (due.shell_pid, identity.as_ref()) {
                                for launcher in ilium_detect::agent_launcher_ancestors(
                                    &system,
                                    Pid::from_u32(root),
                                    owner,
                                    &custom_signatures,
                                ) {
                                    if !agent_launcher_ancestors.contains(&launcher) {
                                        agent_launcher_ancestors.push(launcher);
                                    }
                                }
                            }
                            let cached_screen_classification =
                                (!crate::agent_debug::is_any_debug_sink_enabled(&state))
                                    .then(|| {
                                        reusable_screen_classification(
                                            due.cached_screen_classification.as_ref(),
                                            due.screen_generation,
                                            due.request_generation,
                                            identity.as_ref(),
                                            due.confirmed_goal_owner.as_ref(),
                                        )
                                    })
                                    .flatten();
                            IdentifiedPane {
                                due,
                                agent_launcher_ancestors,
                                identity,
                                cached_screen_classification,
                            }
                        })
                        .collect();

                    let observed_at_unix_millis = observation_unix_millis();
                    let mut current_cached_screens = std::collections::HashSet::new();
                    let screen_snapshots: std::collections::HashMap<
                        NodeId,
                        ilium_pty::ScreenSnapshot,
                    > = {
                        let panes = state.panes.read().await;
                        let mut snapshots =
                            std::collections::HashMap::with_capacity(identified_panes.len());
                        for pane in &identified_panes {
                            if pane.identity.is_none() {
                                continue;
                            }
                            let Some(PaneResource::Terminal(runtime)) =
                                panes.get(&pane.due.pane_id)
                            else {
                                continue;
                            };
                            if let Some(cache) = &pane.cached_screen_classification {
                                // The atomic generation can remain old while the parser
                                // processes output. Only the parser lock proves this
                                // unchanged frame was actually available to observe.
                                if runtime.session.current_screen_generation()
                                    == Some(cache.screen_generation)
                                {
                                    current_cached_screens.insert(pane.due.pane_id);
                                }
                                continue;
                            }
                            let Ok(Some(snapshot)) = runtime
                                .session
                                .current_screen_snapshot_with_limit(2 * 1024 * 1024)
                            else {
                                // A busy or oversized pane must not prevent checks of its peers.
                                continue;
                            };
                            snapshots.insert(pane.due.pane_id, snapshot);
                        }
                        snapshots
                    };

                    let classifications: Vec<ClassifiedPane> = identified_panes
                        .into_iter()
                        .filter_map(|identified| {
                            let due_pane = identified.due;
                            let identity = identified.identity;
                            if identity.is_some()
                                && !current_cached_screens.contains(&due_pane.pane_id)
                                && !screen_snapshots.contains_key(&due_pane.pane_id)
                            {
                                return None;
                            }
                            let (
                                screen_generation,
                                classified_identity,
                                is_fresh_agent_screen,
                                interstitial_prompt_response,
                                screen_classification_cache,
                            ) = if let Some(cache) = identified.cached_screen_classification {
                                (
                                    cache.screen_generation,
                                    cache.classification.clone(),
                                    cache.is_fresh_agent_screen,
                                    cache.interstitial_prompt_response,
                                    cache,
                                )
                            } else {
                                let screen_snapshot = screen_snapshots
                                    .get(&due_pane.pane_id)
                                    .cloned()
                                    .unwrap_or_else(|| ilium_pty::ScreenSnapshot {
                                        generation: due_pane.screen_generation,
                                        text: String::new(),
                                        cursor_position: (0, 0),
                                        dimmed_cells: Vec::new(),
                                    });
                                let classification = classify_identity(
                                    identity.as_ref(),
                                    &screen_snapshot.text,
                                    due_pane.confirmed_goal_owner.as_ref(),
                                );
                                let is_fresh = identity.as_ref().is_some_and(|identity| {
                                    ilium_detect::is_fresh_agent_screen(
                                        &identity.class,
                                        &screen_snapshot.text,
                                    )
                                });
                                let interstitial = identity.as_ref().and_then(|identity| {
                                    ilium_detect::interstitial_prompt_response(
                                        &identity.class,
                                        &screen_snapshot.text,
                                    )
                                });
                                let cache = ScreenClassificationCache {
                                    screen_generation: screen_snapshot.generation,
                                    request_generation: due_pane.request_generation,
                                    identity: identity_key(identity.as_ref()),
                                    input_goal_owner: due_pane.confirmed_goal_owner.clone(),
                                    classification: classification.clone(),
                                    is_fresh_agent_screen: is_fresh,
                                    interstitial_prompt_response: interstitial,
                                };
                                (
                                    screen_snapshot.generation,
                                    classification,
                                    is_fresh,
                                    interstitial,
                                    cache,
                                )
                            };
                            let has_stable_session_owner =
                                identity.as_ref().is_some_and(|identity| {
                                    session_owner_is_stable(
                                        due_pane.session_id.as_deref(),
                                        due_pane.session_agent_class.as_ref(),
                                        due_pane.session_process_id,
                                        due_pane.session_process_started_at_unix_seconds,
                                        due_pane.is_session_identity_invalidated,
                                        identity,
                                        &ambiguous_session_ids,
                                    )
                                });
                            // An otherwise stable session can have been discovered
                            // while native process custody was unavailable. Retry
                            // qualification when the terminal itself has a proof.
                            let claude_session_recheck = has_stable_session_owner
                                && due_pane.claude_session_recheck_due
                                && identity.as_ref().is_some_and(|identity| {
                                    identity.class == ilium_core::AgentClass::Claude
                                });
                            let needs_session_discovery = identity.is_some()
                                && (!has_stable_session_owner
                                    || claude_session_recheck
                                    || (due_pane.session_process_identity_inode.is_none()
                                        && due_pane
                                            .shell_birth_identity
                                            .as_ref()
                                            .and_then(|identity| identity.pidfs_inode())
                                            .is_some()));
                            Some(ClassifiedPane {
                                pane_id: due_pane.pane_id,
                                input: due_pane.input,
                                agent_generation: due_pane.agent_generation,
                                title_generation: due_pane.title_generation,
                                captured_session_id: due_pane.session_id,
                                agent_launcher_ancestors: identified.agent_launcher_ancestors,
                                status: classified_identity.status,
                                identity,
                                screen_generation,
                                observed_at_unix_millis,
                                request_generation: due_pane.request_generation,
                                confirmed_goal_owner: classified_identity.confirmed_goal_owner,
                                is_fresh_agent_screen,
                                is_session_identity_invalidated: due_pane
                                    .is_session_identity_invalidated,
                                invalidated_session_id: due_pane.invalidated_session_id,
                                session_process_id: due_pane.session_process_id,
                                session_process_started_at_unix_seconds: due_pane
                                    .session_process_started_at_unix_seconds,
                                session_process_identity_inode: due_pane
                                    .session_process_identity_inode,
                                session_process_identity: due_pane.session_process_identity,
                                session_identity_changed: false,
                                claude_session_recheck,
                                session_agent_class: due_pane.session_agent_class,
                                pending_generated_session_id: due_pane.pending_generated_session_id,
                                needs_session_discovery,
                                identity_table_generation: (due_pane
                                    .identity_system_generation
                                    .is_some()
                                    || due_pane.table_is_current)
                                    .then_some(due_pane.table_generation),
                                shell_pid: due_pane.shell_pid,
                                shell_birth_identity: due_pane.shell_birth_identity,
                                shell_was_plain: due_pane.shell_was_plain,
                                shell_ownership: shell_ownership
                                    .get(&due_pane.pane_id)
                                    .copied()
                                    .flatten(),
                                activity_evidence: classified_identity.activity_evidence,
                                activity_evidence_line: classified_identity.activity_evidence_line,
                                goal_evidence: classified_identity.goal_evidence,
                                goal_evidence_line: classified_identity.goal_evidence_line,
                                goal_evidence_rule: classified_identity.goal_evidence_rule,
                                goal_evidence_pattern: classified_identity.goal_evidence_pattern,
                                goal_was_retained: classified_identity.goal_was_retained,
                                interstitial_prompt_response,
                                screen_classification_cache,
                            })
                        })
                        .collect();

                    pane_cwds.retain(|pane_id, _| {
                        classifications.iter().any(|pane| {
                            pane.pane_id == *pane_id
                                && (pane.needs_session_discovery
                                    || pane.session_process_identity_inode.is_some())
                        })
                    });

                    // CPU work only reads the immutable process-tree snapshot. Native
                    // discovery refreshes and identity probes run after this receipt on I/O.
                    drop(system);
                    if stop.is_stopped() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "detection evidence cancelled",
                        ));
                    }
                    let optional =
                        |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
                    let mut result_bytes = classifications.len().saturating_mul(8192);
                    for pane in &classifications {
                        result_bytes = result_bytes.saturating_add(
                            pane.agent_launcher_ancestors
                                .capacity()
                                .saturating_mul(std::mem::size_of::<AgentProcessKey>()),
                        );
                        for key in &pane.agent_launcher_ancestors {
                            if let ilium_core::AgentClass::Other(name) = &key.class {
                                result_bytes = result_bytes.saturating_add(name.capacity());
                            }
                        }
                        if stop.is_stopped() {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::Interrupted,
                                "detection evidence cancelled",
                            ));
                        }
                        for amount in [
                            optional(&pane.activity_evidence_line),
                            optional(&pane.goal_evidence_line),
                            optional(
                                &pane
                                    .screen_classification_cache
                                    .classification
                                    .activity_evidence_line,
                            ),
                            optional(
                                &pane
                                    .screen_classification_cache
                                    .classification
                                    .goal_evidence_line,
                            ),
                            optional(&pane.captured_session_id),
                            optional(&pane.invalidated_session_id),
                            optional(&pane.pending_generated_session_id),
                        ] {
                            result_bytes = result_bytes.saturating_add(amount);
                        }
                        for goal in [
                            pane.confirmed_goal_owner.as_ref(),
                            pane.screen_classification_cache.input_goal_owner.as_ref(),
                            pane.screen_classification_cache
                                .classification
                                .confirmed_goal_owner
                                .as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        {
                            result_bytes =
                                result_bytes.saturating_add(optional(&goal.evidence_line));
                        }
                        if let Some(identity) = &pane.identity {
                            result_bytes = result_bytes
                                .saturating_add(identity.process_name.capacity())
                                .saturating_add(identity.matched_signature.capacity());
                        }
                    }
                    for path in pane_cwds.values() {
                        result_bytes =
                            result_bytes.saturating_add(path.capacity().saturating_mul(2));
                    }
                    for session_id in claimed_session_ids.keys() {
                        result_bytes = result_bytes.saturating_add(session_id.capacity());
                    }
                    for session_id in &ambiguous_session_ids {
                        result_bytes = result_bytes.saturating_add(session_id.capacity());
                    }
                    if result_bytes > EVIDENCE_RESULT_BYTES {
                        return Err(std::io::Error::other(
                            "detection evidence result exceeds retained admission",
                        ));
                    }
                    Ok((
                        classifications,
                        pane_cwds,
                        claimed_session_ids,
                        ambiguous_session_ids,
                        detection_settings_revision,
                        detection_config,
                        result_bytes,
                    ))
                })
            },
        ),
    )
    .await
    .map_err(|_| {
        execution_error(
            "detection evidence deadline expired; native callback remains owned until it exits",
        )
    })?
    .map_err(execution_error)?;
    let (cpu_evidence, _cpu_retention) = evidence.into_parts();
    let (
        mut classifications,
        pane_cwds,
        captured_claims,
        captured_ambiguous_session_ids,
        detection_settings_revision,
        detection_config,
        captured_result_bytes,
    ) = cpu_evidence;

    // Process refresh, cwd fallback and current-identity checks are native I/O.
    // Run them after CPU classification and before any transcript lookup, with
    // a separate retained receipt so cancellation cannot release their buffers.
    let mut discovery_input_bytes = classifications.len().saturating_mul(std::mem::size_of::<(
        NodeId,
        ilium_detect::AgentIdentity,
        Option<std::path::PathBuf>,
        bool,
        Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
        Option<u64>,
        Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
    )>());
    for pane in &classifications {
        let Some(identity) = pane.identity.as_ref() else {
            continue;
        };
        discovery_input_bytes = discovery_input_bytes
            .saturating_add(identity.process_name.capacity())
            .saturating_add(identity.matched_signature.capacity());
        if let ilium_core::AgentClass::Other(name) = &identity.class {
            discovery_input_bytes = discovery_input_bytes.saturating_add(name.capacity());
        }
        if pane.needs_session_discovery || pane.session_process_identity_inode.is_some() {
            discovery_input_bytes = discovery_input_bytes.saturating_add(
                pane_cwds
                    .get(&pane.pane_id)
                    .unwrap_or(&state.session_cwd)
                    .capacity()
                    .saturating_mul(2),
            );
        }
    }
    discovery_input_bytes = discovery_input_bytes
        .saturating_add(MAX_DUE_PANES.saturating_mul(std::mem::size_of::<Pid>()));
    if classifications.iter().any(|pane| {
        pane.identity.is_some()
            && (pane.needs_session_discovery || pane.session_process_identity_inode.is_some())
    }) {
        discovery_input_bytes =
            discovery_input_bytes.saturating_add(state.session_cwd.capacity().saturating_mul(2));
    }
    if discovery_input_bytes > EVIDENCE_INPUT_BYTES {
        return Err(execution_error(
            "detection process discovery inputs exceed admitted bytes",
        ));
    }
    let discovery_reservation = execution
        .foundation
        .try_reserve(
            Lane::Io,
            JobCost {
                input_bytes: discovery_input_bytes,
                result_bytes: if classifications.iter().any(|pane| {
                    pane.identity.is_some()
                        && (pane.needs_session_discovery
                            || pane.session_process_identity_inode.is_some())
                }) {
                    DISCOVERY_RESULT_BYTES
                } else {
                    1024 * 1024
                },
            },
        )
        .map_err(|error| execution_error(format!("{error:?}")))?;
    let discovery_requests: Vec<_> = classifications
        .iter()
        .filter_map(|pane| {
            pane.identity.clone().map(|identity| {
                let project_cwd = (pane.needs_session_discovery
                    || pane.session_process_identity_inode.is_some())
                .then(|| {
                    pane_cwds
                        .get(&pane.pane_id)
                        .unwrap_or(&state.session_cwd)
                        .clone()
                });
                (
                    pane.pane_id,
                    identity,
                    project_cwd,
                    pane.needs_session_discovery,
                    pane.shell_birth_identity.clone(),
                    pane.session_process_identity_inode,
                    pane.session_process_identity.clone(),
                )
            })
        })
        .collect();
    let discovery_process_table = Arc::clone(system);
    let discovery_session_cwd = state.session_cwd.clone();
    let discovery_evidence = tokio::time::timeout_at(
        evidence_deadline,
        execution.run_reserved(
            discovery_reservation,
            move |context: ilium_execution::JobContext| -> Result<_, std::io::Error> {
                let mut discovery_pids: Vec<Pid> = discovery_requests
                    .iter()
                    .filter(|(_, _, _, needs_discovery, _, birth, _)| {
                        *needs_discovery || birth.is_some()
                    })
                    .map(|(_, identity, _, _, _, _, _)| Pid::from_u32(identity.pid))
                    .collect();
                discovery_pids.sort_unstable();
                discovery_pids.dedup();
                // Hold the kernel identity before refreshing any process facts;
                // a reused PID cannot inherit the subsequent discovery result.
                let process_identities: std::collections::HashMap<_, _> = discovery_pids
                    .iter()
                    .filter_map(|pid| {
                        ilium_platform::process_control::capture_pty_process(pid.as_u32())
                            .ok()
                            .map(|identity| (*pid, Arc::new(identity)))
                    })
                    .collect();
                let changed_identities: std::collections::HashSet<_> = discovery_requests
                    .iter()
                    .filter_map(|(pane_id, identity, _, _, _, birth, retained)| {
                        cached_session_owner_changed(
                            *birth,
                            process_identities
                                .get(&Pid::from_u32(identity.pid))
                                .and_then(|proof| proof.pidfs_inode()),
                            retained.as_ref().map(|proof| {
                                ilium_platform::process_control::captured_process_is_current(proof)
                                    .unwrap_or(false)
                            }),
                        )
                        .then_some(*pane_id)
                    })
                    .collect();
                // Stable owners need only the bounded identity check above; do not
                // refresh their command lines and cwd on every detection tick.
                discovery_pids.retain(|pid| {
                    discovery_requests.iter().any(|(pane_id, identity, _, needs, _, _, _)| {
                        identity.pid == pid.as_u32() && (*needs || changed_identities.contains(pane_id))
                    })
                });
                let mut process_table = discovery_process_table
                    .system
                    .lock()
                    .map_err(|_| std::io::Error::other("process table lock poisoned"))?;
                crate::session_id::refresh_for_discovery(&mut process_table, &discovery_pids);
                let mut snapshots = std::collections::HashMap::with_capacity(discovery_pids.len());
                for (pane_id, identity, project_cwd, needs_discovery, shell_identity, _, _) in
                    &discovery_requests
                {
                    if context.stop_requested() {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                    }
                    if *needs_discovery || changed_identities.contains(pane_id) {
                        let cwd = project_cwd.as_deref().unwrap_or(&discovery_session_cwd);
                        snapshots.insert(
                            *pane_id,
                            crate::session_id::capture_process_discovery(
                                &process_table,
                                Pid::from_u32(identity.pid),
                                cwd,
                                process_identities
                                    .get(&Pid::from_u32(identity.pid))
                                    .filter(|agent| {
                                        shell_identity.as_ref().is_some_and(|shell| {
                                            ilium_platform::process_control::captured_process_descends_from(
                                                agent, shell,
                                            )
                                            .unwrap_or(false)
                                        })
                                    })
                                    .cloned(),
                            ),
                        );
                    }
                }
                drop(process_table);
                let mut stale_panes = std::collections::HashSet::new();
                for (pane_id, identity, _, _, _, _, _) in &discovery_requests {
                    if context.stop_requested() {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                    }
                    if !crate::agent_identity_guard::matches_current_agent_identity(identity) {
                        stale_panes.insert(*pane_id);
                    }
                }
                let mut result_bytes = snapshots.capacity().saturating_mul(std::mem::size_of::<(
                    NodeId,
                    Option<crate::session_id::ProcessDiscoverySnapshot>,
                )>());
                result_bytes = result_bytes.saturating_add(
                    stale_panes
                        .capacity()
                        .saturating_mul(std::mem::size_of::<NodeId>()),
                );
                result_bytes = result_bytes.saturating_add(
                    changed_identities.capacity().saturating_mul(std::mem::size_of::<NodeId>()),
                );
                for snapshot in snapshots.values().flatten() {
                    result_bytes = result_bytes
                        .saturating_add(
                            snapshot
                                .process_cwd
                                .as_ref()
                                .map_or(0, |path| path.capacity().saturating_mul(2)),
                        )
                        .saturating_add(
                            snapshot
                                .arguments
                                .capacity()
                                .saturating_mul(std::mem::size_of::<String>()),
                        );
                    for argument in &snapshot.arguments {
                        result_bytes = result_bytes.saturating_add(argument.capacity());
                    }
                }
                if result_bytes > DISCOVERY_RESULT_BYTES {
                    return Err(std::io::Error::other(
                        "detection process discovery result exceeds retained admission",
                    ));
                }
                Ok((snapshots, stale_panes, changed_identities, result_bytes))
            },
        ),
    )
    .await
    .map_err(|_| execution_error("detection process discovery deadline expired"))?
    .map_err(execution_error)?;
    let (discovery_result, _discovery_retention) = discovery_evidence.into_parts();
    let (discovery_snapshots, stale_classifications, changed_identities, _) = discovery_result;
    for pane in &mut classifications {
        if changed_identities.contains(&pane.pane_id) {
            pane.needs_session_discovery = true;
            pane.session_identity_changed = true;
        }
        if !stale_classifications.contains(&pane.pane_id) {
            continue;
        }
        // Keep stale rows so reconciliation revokes the current input epoch,
        // while preventing them from contributing transcript evidence.
        pane.identity = None;
        pane.needs_session_discovery = false;
        pane.confirmed_goal_owner = None;
        pane.is_fresh_agent_screen = false;
        pane.interstitial_prompt_response = None;
        pane.activity_evidence = None;
        pane.activity_evidence_line = None;
        pane.goal_evidence = None;
        pane.goal_evidence_line = None;
        pane.goal_evidence_rule = None;
        pane.goal_evidence_pattern = None;
        pane.goal_was_retained = false;
        let unavailable = classify_identity(None, "", None);
        pane.status = unavailable.status.clone();
        pane.screen_classification_cache = ScreenClassificationCache {
            screen_generation: pane.screen_generation,
            request_generation: pane.request_generation,
            identity: None,
            input_goal_owner: None,
            classification: unavailable,
            is_fresh_agent_screen: false,
            interstitial_prompt_response: None,
        };
    }
    // The coordinator is the only owner of exclusive claims. Filesystem reads
    // and JSON decoding yield typed evidence; neither worker lane may claim a
    // session. The sorted due-pane order is stable across map iteration order.
    // Reserve enough of the retained 64 MiB result before duplicating claims
    // or formatting exclusions. The factor covers the temporary excluded set,
    // sorted trace list, joined trace text and persistent debug exclusions;
    // 512 KiB per attempt covers bounded descriptor identities and phase text.
    let map_bytes = |capacity: usize, entry_bytes: usize| {
        capacity
            .saturating_mul(entry_bytes.saturating_add(1))
            .saturating_add(16)
    };
    let claim_count = captured_claims
        .len()
        .saturating_add(captured_ambiguous_session_ids.len());
    let claim_key_bytes = captured_claims
        .keys()
        .chain(captured_ambiguous_session_ids.iter())
        .fold(0usize, |bytes, session_id| {
            bytes.saturating_add(session_id.capacity())
        });
    let per_attempt_claim_bytes = claim_key_bytes
        .saturating_mul(6)
        .saturating_add(claim_count.saturating_mul(6 * std::mem::size_of::<String>() + 256));
    let mut preflight_bytes = captured_result_bytes
        .saturating_add(map_bytes(
            captured_claims.capacity(),
            std::mem::size_of::<(String, NodeId)>(),
        ))
        .saturating_add(map_bytes(
            captured_ambiguous_session_ids.capacity(),
            std::mem::size_of::<String>(),
        ))
        .saturating_add(map_bytes(
            discovery_snapshots.capacity(),
            std::mem::size_of::<(NodeId, Option<crate::session_id::ProcessDiscoverySnapshot>)>(),
        ))
        .saturating_add(map_bytes(
            stale_classifications.capacity(),
            std::mem::size_of::<NodeId>(),
        ))
        .saturating_add(map_bytes(
            pane_cwds.capacity(),
            std::mem::size_of::<(NodeId, std::path::PathBuf)>(),
        ))
        .saturating_add(map_bytes(
            captured_claims.capacity(),
            std::mem::size_of::<(String, NodeId)>(),
        ))
        .saturating_add(claim_key_bytes);
    for pane in classifications
        .iter()
        .filter(|pane| pane.needs_session_discovery)
    {
        let pane_text_bytes = pane
            .pending_generated_session_id
            .as_ref()
            .map_or(0, String::capacity)
            .saturating_add(
                pane.invalidated_session_id
                    .as_ref()
                    .map_or(0, String::capacity),
            )
            .saturating_add(
                pane_cwds
                    .get(&pane.pane_id)
                    .unwrap_or(&state.session_cwd)
                    .capacity(),
            )
            .saturating_add(
                match pane.identity.as_ref().map(|identity| &identity.class) {
                    Some(ilium_core::AgentClass::Other(name)) => name.capacity(),
                    _ => 0,
                },
            );
        preflight_bytes = preflight_bytes
            .saturating_add(512 * 1024)
            .saturating_add(per_attempt_claim_bytes)
            .saturating_add(pane_text_bytes.saturating_mul(6));
    }
    if preflight_bytes > EVIDENCE_RESULT_BYTES {
        return Err(execution_error(
            "staged detection coordinator would exceed retained admission",
        ));
    }
    let mut claimed_session_ids = captured_claims.clone();
    let mut discovered_session_ids: std::collections::HashMap<
        NodeId,
        crate::session_id::DiscoveredSession,
    > = std::collections::HashMap::new();
    let mut session_discovery_traces: std::collections::HashMap<
        NodeId,
        Vec<crate::session_id::SessionDiscoveryPhase>,
    > = std::collections::HashMap::new();
    let mut session_discovery_exclusions: std::collections::HashMap<NodeId, Vec<String>> =
        std::collections::HashMap::new();
    tokio::time::timeout_at(evidence_deadline, async {
        for pane in &classifications {
            if !pane.needs_session_discovery {
                continue;
            }
            let Some(identity) = pane.identity.as_ref() else {
                continue;
            };
            if pane.claude_session_recheck {
                let process = discovery_snapshots
                    .get(&pane.pane_id)
                    .and_then(Option::as_ref)
                    .and_then(|snapshot| snapshot.process_identity.clone());
                let Some(process) = process else {
                    continue;
                };
                let project = pane_cwds
                    .get(&pane.pane_id)
                    .unwrap_or(&state.session_cwd)
                    .clone();
                let current = crate::session_id::claude_session_record_staged(
                    &execution,
                    identity.pid,
                    process,
                    project,
                )
                .await;
                if !claude_session_record_requires_rediscovery(
                    pane.captured_session_id.as_deref(),
                    current.as_deref(),
                ) {
                    continue;
                }
            }
            let mut exclusion_details: Vec<String> = claimed_session_ids
                .iter()
                .filter(|(_, owner)| **owner != pane.pane_id)
                .map(|(session_id, owner)| {
                    format!("{session_id} (already owned by pane {})", owner.0)
                })
                .collect();
            exclusion_details.extend(
                captured_ambiguous_session_ids
                    .iter()
                    .map(|session_id| format!("{session_id} (claimed by multiple panes)")),
            );
            let mut excluded_session_ids: std::collections::HashSet<String> = claimed_session_ids
                .iter()
                .filter(|(_, owner)| **owner != pane.pane_id)
                .map(|(session_id, _)| session_id.clone())
                .collect();
            excluded_session_ids.extend(captured_ambiguous_session_ids.iter().cloned());
            let project_cwd = pane_cwds.get(&pane.pane_id).unwrap_or(&state.session_cwd);
            let process_id = identity.pid;
            let provider_homes = execution
                .run(
                    Lane::Io,
                    JobCost {
                        input_bytes: 2 * 1024 * 1024,
                        result_bytes: 32 * 1024,
                    },
                    move |context: ilium_execution::JobContext| -> Result<_, std::io::Error> {
                        if context.stop_requested() {
                            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                        }
                        Ok(ilium_platform::process_info::agent_provider_homes(
                            process_id,
                        ))
                    },
                )
                .await
                .ok()
                .and_then(|result| result.view().clone());
            let home = provider_homes
                .as_ref()
                .map_or(&state.home_dir, |homes| &homes.home);
            let mut transcript_locator = TranscriptLocator::new_bounded(
                home,
                project_cwd,
                crate::session_id::TRANSCRIPT_READ_LIMITS,
            );
            if let Some(homes) = provider_homes {
                transcript_locator = transcript_locator
                    .with_claude_config_dir(&homes.claude_config)
                    .with_codex_home(&homes.codex_home);
            }
            // A resumed process can keep the old descriptor open until its
            // transition finishes. That identity stays excluded on every rank.
            if pane.is_session_identity_invalidated
                && pane
                    .session_process_id
                    .is_some_and(|pid| pid == identity.pid)
            {
                excluded_session_ids.extend(pane.invalidated_session_id.iter().cloned());
                exclusion_details.extend(pane.invalidated_session_id.iter().map(|session_id| {
                    format!(
                        "{session_id} (invalidated for the still-running process {})",
                        identity.pid
                    )
                }));
            }
            exclusion_details.sort();
            exclusion_details.dedup();
            session_discovery_exclusions.insert(pane.pane_id, exclusion_details);
            let generated_candidate = if let Some(session_id) = pane
                .pending_generated_session_id
                .as_ref()
                .filter(|session_id| {
                    identity.class == ilium_core::AgentClass::Claude
                        && !excluded_session_ids.contains(*session_id)
                }) {
                crate::session_id::verify_session_staged(
                    &execution,
                    &transcript_locator,
                    &identity.class,
                    session_id,
                )
                .await?
                .map(|_| crate::session_id::DiscoveredSession {
                    session_id: session_id.clone(),
                    source: crate::session_id::DiscoverySource::GeneratedAtLaunch,
                    transcript_path: None,
                })
            } else {
                None
            };
            let (discovered_session, mut discovery_phases) = if let Some(generated_session) =
                generated_candidate
            {
                (
                    Some(generated_session.clone()),
                    vec![crate::session_id::SessionDiscoveryPhase {
                        phase: "generated launch identity",
                        outcome: "resolved",
                        detail: format!(
                            "ilium-supplied Claude session {} has a project-verified transcript",
                            generated_session.session_id
                        ),
                    }],
                )
            } else {
                let generated_detail = match &pane.pending_generated_session_id {
                    None => "no ilium-generated launch identity was pending".to_string(),
                    Some(session_id) if identity.class != ilium_core::AgentClass::Claude => {
                        format!("pending identity {session_id} belongs to a non-Claude process")
                    }
                    Some(session_id) if excluded_session_ids.contains(session_id) => {
                        format!("pending identity {session_id} is already claimed or invalidated")
                    }
                    Some(session_id) => format!(
                        "pending identity {session_id} has no verified project transcript yet"
                    ),
                };
                let attempt = crate::session_id::discover_with_trace_staged(
                    &execution,
                    discovery_snapshots
                        .get(&pane.pane_id)
                        .and_then(Option::as_ref),
                    identity.pid,
                    &identity.class,
                    &transcript_locator,
                    project_cwd,
                    pane.is_session_identity_invalidated
                        && pane
                            .session_process_id
                            .is_none_or(|pid| pid == identity.pid),
                    &excluded_session_ids,
                )
                .await?;
                let mut phases = vec![crate::session_id::SessionDiscoveryPhase {
                    phase: "generated launch identity",
                    outcome: "unresolved",
                    detail: generated_detail,
                }];
                phases.extend(attempt.phases);
                (attempt.discovered, phases)
            };
            // A budget exhausted in any rank invalidates earlier evidence too.
            let discovered_session = if transcript_locator.read_limit_reached() {
                None
            } else {
                discovered_session.filter(|session| {
                    !pane.claude_session_recheck
                        || session.source == crate::session_id::DiscoverySource::ClaudeSessionRecord
                })
            };
            discovery_phases.push(crate::session_id::SessionDiscoveryPhase {
                phase: "overall result",
                outcome: if discovered_session.is_some() {
                    "resolved"
                } else {
                    "unresolved"
                },
                detail: discovered_session.as_ref().map_or_else(
                    || "no admissible ownership evidence resolved a session".to_string(),
                    |session| format!("selected {} from {:?}", session.session_id, session.source),
                ),
            });
            session_discovery_traces.insert(pane.pane_id, discovery_phases);
            if let Some(discovered_session) = discovered_session {
                tracing::debug!(
                    pane_id = ?pane.pane_id,
                    session_id = discovered_session.session_id,
                    source = ?discovered_session.source,
                    "resolved project-verified agent session"
                );
                claimed_session_ids.insert(discovered_session.session_id.clone(), pane.pane_id);
                discovered_session_ids.insert(pane.pane_id, discovered_session);
            }
        }
        Ok::<(), crate::error::ServerError>(())
    })
    .await
    .map_err(|_| {
        execution_error(
            "staged detection evidence deadline expired; callbacks remain owned until exit",
        )
    })??;

    // Staged discovery can outlive its process snapshot. A final admitted
    // native probe fences a PID that exited, execed, or was reused while the
    // coordinator was awaiting I/O and CPU receipts. It cannot grant claims.
    let identity_check_reservation = execution
        .foundation
        .try_reserve(
            Lane::Io,
            JobCost {
                input_bytes: 8 * 1024 * 1024,
                result_bytes: 1024 * 1024,
            },
        )
        .map_err(|error| execution_error(format!("{error:?}")))?;
    type IdentityCheck = (
        NodeId,
        ilium_detect::AgentIdentity,
        Option<std::path::PathBuf>,
        bool,
        Option<Arc<ilium_platform::process_control::PtyProcessIdentity>>,
    );
    let identity_checks: Vec<IdentityCheck> = classifications
        .iter()
        .filter_map(|pane| {
            pane.identity.clone().map(|identity| {
                let project_cwd = discovered_session_ids
                    .get(&pane.pane_id)
                    .filter(|discovered| {
                        discovered.source != crate::session_id::DiscoverySource::GeneratedAtLaunch
                    })
                    .map(|_| {
                        pane_cwds
                            .get(&pane.pane_id)
                            .unwrap_or(&state.session_cwd)
                            .clone()
                    });
                let has_discovered_session = discovered_session_ids.contains_key(&pane.pane_id);
                let process_identity = discovery_snapshots
                    .get(&pane.pane_id)
                    .and_then(Option::as_ref)
                    .and_then(|snapshot| snapshot.process_identity.clone());
                (
                    pane.pane_id,
                    identity,
                    project_cwd,
                    has_discovered_session,
                    process_identity,
                )
            })
        })
        .collect();
    let stale_panes = tokio::time::timeout_at(
        evidence_deadline,
        execution.run_reserved(
            identity_check_reservation,
            move |context: ilium_execution::JobContext| -> Result<_, std::io::Error> {
                let mut stale = std::collections::HashSet::new();
                for (pane_id, identity, project_cwd, has_discovered_session, process_identity) in
                    identity_checks
                {
                    if context.stop_requested() {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                    }
                    if !crate::agent_identity_guard::matches_current_agent_identity(&identity)
                        || !ilium_platform::process_control::is_running(identity.pid)
                        || (has_discovered_session
                            && process_identity.as_ref().is_some_and(|proof| {
                                !ilium_platform::process_control::captured_process_is_current(proof)
                                    .unwrap_or(false)
                            }))
                        || project_cwd.as_deref().is_some_and(|project_cwd| {
                            !crate::session_id::current_process_project_matches(
                                identity.pid,
                                project_cwd,
                            )
                        })
                    {
                        stale.insert(pane_id);
                    }
                }
                Ok(stale)
            },
        ),
    )
    .await
    .map_err(|_| execution_error("staged detection final identity check deadline expired"))?
    .map_err(execution_error)?;
    discovered_session_ids.retain(|pane_id, _| !stale_panes.view().contains(pane_id));

    // The first receipt remains retained while the coordinator copies claims
    // and accumulates traces. Include both map storage and cloned key buffers
    // in its existing result reservation, not only each stored value.
    let mut staged_result_bytes = map_bytes(
        captured_claims.capacity(),
        std::mem::size_of::<(String, NodeId)>(),
    )
    .saturating_add(map_bytes(
        captured_ambiguous_session_ids.capacity(),
        std::mem::size_of::<String>(),
    ))
    .saturating_add(map_bytes(
        discovery_snapshots.capacity(),
        std::mem::size_of::<(NodeId, Option<crate::session_id::ProcessDiscoverySnapshot>)>(),
    ))
    .saturating_add(map_bytes(
        pane_cwds.capacity(),
        std::mem::size_of::<(NodeId, std::path::PathBuf)>(),
    ))
    .saturating_add(map_bytes(
        claimed_session_ids.capacity(),
        std::mem::size_of::<(String, NodeId)>(),
    ))
    .saturating_add(map_bytes(
        session_discovery_traces.capacity(),
        std::mem::size_of::<(NodeId, Vec<crate::session_id::SessionDiscoveryPhase>)>(),
    ))
    .saturating_add(map_bytes(
        session_discovery_exclusions.capacity(),
        std::mem::size_of::<(NodeId, Vec<String>)>(),
    ))
    .saturating_add(map_bytes(
        discovered_session_ids.capacity(),
        std::mem::size_of::<(NodeId, crate::session_id::DiscoveredSession)>(),
    ));
    for session_id in claimed_session_ids.keys() {
        staged_result_bytes = staged_result_bytes.saturating_add(session_id.capacity());
    }
    for phases in session_discovery_traces.values() {
        staged_result_bytes = staged_result_bytes.saturating_add(
            phases
                .capacity()
                .saturating_mul(std::mem::size_of::<crate::session_id::SessionDiscoveryPhase>()),
        );
        for phase in phases {
            staged_result_bytes = staged_result_bytes.saturating_add(phase.detail.capacity());
        }
    }
    for exclusions in session_discovery_exclusions.values() {
        staged_result_bytes = staged_result_bytes.saturating_add(
            exclusions
                .capacity()
                .saturating_mul(std::mem::size_of::<String>()),
        );
        for exclusion in exclusions {
            staged_result_bytes = staged_result_bytes.saturating_add(exclusion.capacity());
        }
    }
    for discovered in discovered_session_ids.values() {
        staged_result_bytes = staged_result_bytes
            .saturating_add(discovered.session_id.capacity())
            .saturating_add(
                discovered
                    .transcript_path
                    .as_ref()
                    .map_or(0, |path| path.capacity()),
            );
    }
    if captured_result_bytes.saturating_add(staged_result_bytes) > EVIDENCE_RESULT_BYTES {
        return Err(execution_error(
            "staged detection result exceeds retained admission",
        ));
    }

    // Phase 3: brief write-locked critical section applying results.
    // Hold the settings read lock through the tree/pane update. If an update
    // landed while this batch was classifying, discard this stale batch; if
    // one arrives afterward, its forced-due reschedule wins after this lock
    // is released.
    let current_detection_settings = state.agent_detection_settings.read().await;
    if current_detection_settings.revision != detection_settings_revision {
        return Ok(());
    }
    let sound_settings = state.sound_settings.read().await.clone();
    let notification_settings = *state.notifications_config.read().await;
    let mut pending_notifications = Vec::new();
    let mut pending_sounds = Vec::new();
    let mut completed_pane_ids = Vec::new();
    let mut pending_title_clears = Vec::new();
    let mut pending_empty_title_checks = Vec::new();
    let mut pending_activity_updates = Vec::new();
    let mut pending_debug_events = Vec::new();
    let mut pending_detection_evidence = Vec::new();
    let mut pending_auto_answers = Vec::new();
    {
        // Lock ordering: `tree` before `panes` (see `ServerState` docs).
        let mut tree = state.tree.write().await;
        let mut panes = state.panes.write().await;

        // Claims may change while native evidence is running. Reconcile again
        // under the sole mutation owner before accepting any new identity.
        let (current_claims, current_ambiguous) =
            partition_session_claims(panes.iter().filter_map(|(pane_id, resource)| {
                match resource {
                    PaneResource::Terminal(runtime)
                        if !runtime.is_session_identity_invalidated
                            && runtime.verified_agent_exit.is_none() =>
                    {
                        runtime
                            .session_id
                            .as_ref()
                            .map(|session_id| (session_id.clone(), *pane_id))
                    }
                    _ => None,
                }
            }));
        discovered_session_ids.retain(|pane_id, discovered| {
            !current_ambiguous.contains(&discovered.session_id)
                && current_claims
                    .get(&discovered.session_id)
                    .is_none_or(|owner| owner == pane_id)
        });

        // An unavailable oldest batch must not monopolize the next batch.
        // Retrying an observation changes scheduling only, never freshness.
        for (pane_id, request_generation, agent_generation) in &attempted_panes {
            if classifications.iter().any(|pane| pane.pane_id == *pane_id) {
                continue;
            }
            if let Some(PaneResource::Terminal(runtime)) = panes.get_mut(pane_id) {
                if runtime.detection_schedule.request_generation == *request_generation
                    && runtime.agent_generation == *agent_generation
                {
                    runtime.detection_schedule.next_due =
                        unavailable_observation_retry(Instant::now());
                }
            }
        }

        for classified_pane in classifications.iter().cloned() {
            let pane_id = classified_pane.pane_id;
            let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pane_id) else {
                // The pane was closed (or is no longer a terminal) between
                // phase 1's snapshot and this phase -- nothing left to
                // apply a status update to.
                continue;
            };

            if !runtime
                .session
                .input_handle()
                .same_session(&classified_pane.input)
                || runtime.agent_generation != classified_pane.agent_generation
                || runtime.title_generation != classified_pane.title_generation
                || runtime.session_id != classified_pane.captured_session_id
                || runtime.is_session_identity_invalidated
                    != classified_pane.is_session_identity_invalidated
                || runtime.invalidated_session_id != classified_pane.invalidated_session_id
                || runtime.session_process_id != classified_pane.session_process_id
                || runtime.session_process_started_at_unix_seconds
                    != classified_pane.session_process_started_at_unix_seconds
                || runtime.session_agent_class != classified_pane.session_agent_class
                || runtime.session_process_identity_inode
                    != classified_pane.session_process_identity_inode
                || match (
                    &runtime.session_process_identity,
                    &classified_pane.session_process_identity,
                ) {
                    (Some(current), Some(captured)) => !Arc::ptr_eq(current, captured),
                    (None, None) => false,
                    _ => true,
                }
                || runtime.pending_generated_session_id
                    != classified_pane.pending_generated_session_id
                || (classified_pane.needs_session_discovery
                    && tree.pane_cwd(pane_id)
                        != pane_cwds.get(&pane_id).map(std::path::PathBuf::as_path))
            {
                continue;
            }
            // A user-triggered force request that arrived after phase 2's
            // snapshot explicitly asks for a newer sample. Never let this stale
            // pass overwrite that request's due deadline or status.
            if runtime.detection_schedule.request_generation != classified_pane.request_generation {
                runtime.detection_schedule.next_due = runtime.detection_schedule.next_due.min(now);
                continue;
            }

            if stale_panes.view().contains(&pane_id) {
                if runtime.agent_input_available {
                    runtime
                        .agent_input_cancel
                        .send_modify(|generation| *generation = generation.wrapping_add(1));
                }
                runtime.agent_input_available = false;
                runtime.cancel_agent_owned_delivery();
                runtime.detection_schedule.next_due = runtime.detection_schedule.next_due.min(now);
                continue;
            }

            if classified_pane.claude_session_recheck {
                runtime.next_claude_session_recheck = now + Duration::from_secs(3);
            }

            runtime.agent_launcher_ancestors = classified_pane.agent_launcher_ancestors.clone();

            // Preserve the ownership state that discovery evaluated. Runtime
            // fields may be cleared or replaced below before the diagnostic
            // event is assembled, but the log must show both sides of the
            // decision instead of reconstructing the old side afterward.
            let session_id_before_check = runtime.session_id.clone();
            let session_process_id_before_check = runtime.session_process_id;
            let invalidated_session_id_before_check = runtime.invalidated_session_id.clone();
            let identity_was_invalidated_before_check = runtime.is_session_identity_invalidated;
            let transition_correlation_id_before_check =
                runtime.pending_session_transition_correlation_id.clone();

            // PTY output can arrive continuously while an agent works. Applying
            // this coherent frame is safe, but it must not push the next check
            // to a slow tier when a newer frame already exists. The focused-tier
            // delay converges promptly without turning animated output into an
            // unbounded process-table scan loop.
            //
            // Scoped to panes where an agent process was actually identified:
            // per ARCHITECTURE.md "Poll cadence", `Idle`/`Done`/`PlainShell` panes are
            // meant to poll slow specifically *because* they don't change on
            // their own -- but an ordinary shell can still produce continuous
            // PTY output on its own (`tail -f`, a build log, `top`). Without
            // this scope, such a pane's screen generation would keep bumping
            // between snapshot and apply forever, pinning it to
            // `FOCUSED_POLL_INTERVAL` and defeating the slow tier's entire
            // purpose of not burning CPU on a process-table scan for panes
            // that were never running an agent to begin with.
            let screen_changed_after_snapshot = classified_pane.identity.is_some()
                && runtime.session.screen_generation() != classified_pane.screen_generation;

            let previous_process_key = runtime.agent_process_key.clone();
            // Only the PTY's directly owned child receipt can prove a cause.
            // A nested agent's missing process-table row is never its exit
            // receipt, even when the original pane shell has exited.
            if let (Some(owner), Some(exit)) = (
                runtime.agent_process_key.clone(),
                runtime.session.child_exit(),
            ) {
                if exit.process_id == Some(owner.process_id) {
                    let (outcome, signal_name) = match &exit.cause {
                        PtyExitCause::ExitCode(code) => (AgentExitOutcome::ExitCode(*code), None),
                        PtyExitCause::Signal(signal) => {
                            (AgentExitOutcome::Signal, Some(signal.as_str()))
                        }
                    };
                    runtime.record_verified_agent_exit(
                        runtime.agent_generation,
                        &owner,
                        outcome,
                        signal_name,
                    );
                }
            }
            let process_was_replaced = if let Some(identity) = classified_pane.identity.as_ref() {
                match runtime.adopt_agent_process(identity) {
                    Ok(replaced) => replaced,
                    Err(error) => {
                        runtime.agent_input_available = false;
                        runtime.cancel_agent_owned_delivery();
                        tracing::error!(?pane_id, %error, "agent ownership update refused");
                        continue;
                    }
                }
            } else {
                false
            };
            if matches!(&runtime.origin, crate::pane::TerminalOrigin::PlainShell)
                != classified_pane.shell_was_plain
            {
                runtime.detection_schedule.next_due = runtime.detection_schedule.next_due.min(now);
                continue;
            }
            let shell_ownership = classified_pane.shell_ownership;
            let shell_foreground = shell_ownership == Some(true);
            let was_input_available = runtime.agent_input_available;
            runtime.agent_input_available = classified_pane.identity.is_some()
                && runtime.verified_agent_exit.is_none()
                // An unreadable foreground probe cannot keep an admitted
                // automatic writer alive; None is not evidence of an agent.
                && shell_ownership == Some(false);
            if was_input_available && !runtime.agent_input_available {
                // Losing a nested agent has no direct PTY child-exit receipt,
                // but it immediately revokes queued agent-owned writes. A
                // manually delivered Enter keeps its historical epoch.
                runtime
                    .agent_input_cancel
                    .send_modify(|generation| *generation = generation.wrapping_add(1));
                runtime.cancel_agent_owned_delivery();
            }
            if runtime.agent_input_available {
                runtime.confirmed_goal_owner = classified_pane.confirmed_goal_owner.clone();
            }
            if process_was_replaced {
                runtime.title_generation = runtime.title_generation.saturating_add(1);
                pending_title_clears.push((pane_id, runtime.title_generation));
                if tree.set_last_prompt(pane_id, None).is_ok() {
                    state.broadcast(ServerEvent::PaneLastPromptChanged {
                        pane_id,
                        last_prompt: None,
                    });
                }
                state.request_snapshot_save();
            }
            runtime.detection_schedule.identity_system_generation =
                classified_pane.identity_table_generation;
            runtime.detection_schedule.cached_identity = classified_pane.identity.clone();
            runtime.detection_schedule.cached_screen_classification =
                Some(classified_pane.screen_classification_cache.clone());

            let (previous_status, previous_progress, has_scheduled_input) =
                tree.get(pane_id)
                    .map(|node| match &node.kind {
                        ilium_core::NodeKind::Pane {
                            status,
                            progress_monitors,
                            scheduled_input,
                            ..
                        } => (
                            Some(status.clone()),
                            progress_monitors.clone(),
                            scheduled_input.is_some(),
                        ),
                        ilium_core::NodeKind::Container(_)
                        | ilium_core::NodeKind::Folder { .. } => (None, Vec::new(), false),
                    })
                    .unwrap_or((None, Vec::new(), false));

            // The detector reports a raw turn. Completion memory and the
            // one-sample Idle hold belong to this server reducer.
            let raw_status = classified_pane.status.clone();
            // An agent that ends its turn while one of this pane's progress
            // monitors still observes a live task is parked, not finished:
            // Ilium will deliver the task result as its next message. It must
            // therefore never become an unread `Done` (bell, sound, desktop
            // notification) -- `ilium_core::project_pane_signals` shows it as
            // parked instead.
            let is_parked_on_monitor = runtime
                .progress_monitors()
                .any(|monitor| monitor.latest_progress.is_live());
            let same_process = classified_pane.identity.as_ref().is_some_and(|identity| {
                previous_process_key.as_ref() == Some(&agent_process_key(identity))
            });
            let new_status = if runtime.agent_input_available {
                settle_agent_status(
                    classified_pane.status,
                    previous_status.as_ref(),
                    same_process,
                    is_parked_on_monitor,
                    &mut runtime.pending_idle_confirmation,
                )
            } else {
                runtime.pending_idle_confirmation = false;
                let availability = runtime
                    .verified_agent_exit
                    .as_ref()
                    .filter(|exit| {
                        exit.generation == runtime.agent_generation
                            && runtime.agent_process_key.as_ref() == Some(&exit.process)
                    })
                    .map(|exit| AgentAvailability::Exited(exit.outcome))
                    .unwrap_or_else(|| {
                        if shell_foreground {
                            AgentAvailability::ShellForeground
                        } else {
                            AgentAvailability::Unverified
                        }
                    });
                unavailable_agent_status(
                    previous_status.as_ref(),
                    runtime.agent_process_key.as_ref(),
                    availability,
                    runtime.session_id.as_deref(),
                    runtime.last_agent_prompt.as_deref(),
                    runtime.latest_agent_prompt_unavailable,
                    runtime
                        .verified_agent_exit
                        .as_ref()
                        .and_then(|exit| exit.signal_name.as_deref()),
                )
            };
            let previous_signals = previous_status.as_ref().map(|status| {
                let effect_baseline = if same_process {
                    status
                        .agent_recovery()
                        .map(|recovery| PaneStatus::Agent(recovery.last_known_state.clone()))
                } else {
                    None
                };
                ilium_core::project_pane_signals(
                    effect_baseline.as_ref().unwrap_or(status),
                    &previous_progress,
                    has_scheduled_input,
                    None,
                )
            });
            let new_signals = ilium_core::project_pane_signals(
                &new_status,
                &previous_progress,
                has_scheduled_input,
                None,
            );

            let polled_interval = interval_for(
                &new_status,
                runtime.detection_schedule.client_focused,
                &detection_config,
            );
            runtime.detection_schedule.current_interval = if is_awaiting_launched_agent(
                &runtime.origin,
                &new_status,
                runtime.detection_schedule.launched_at,
                now,
            ) {
                polled_interval.min(FOCUSED_POLL_INTERVAL)
            } else {
                polled_interval
            };
            runtime.detection_schedule.wake_on_output =
                wakes_on_output(&new_status, runtime.detection_schedule.client_focused);
            runtime.detection_schedule.next_due =
                if screen_changed_after_snapshot || runtime.pending_idle_confirmation {
                    // Bounded catch-up, not a flat 1s reschedule: a pane whose
                    // configured `working_poll_interval` is already below
                    // `FOCUSED_POLL_INTERVAL` (the minimum is 500ms, see
                    // `config::MINIMUM_POLL_INTERVAL`) must keep polling at its
                    // own faster tier, not get slowed down by this branch --
                    // the whole point of which is to never push a pane to a
                    // slower tier than it would otherwise get.
                    now + FOCUSED_POLL_INTERVAL.min(runtime.detection_schedule.current_interval)
                } else {
                    now + runtime.detection_schedule.current_interval
                };

            let detected_agent_class = classified_pane
                .identity
                .as_ref()
                .map(|identity| identity.class.clone());
            runtime.detected_agent_process_id = classified_pane
                .identity
                .as_ref()
                .map(|identity| identity.pid);
            runtime.detected_agent_class = detected_agent_class.clone();

            // Reserve before leaving this lock. A repaint of the same dialog
            // cannot schedule another key, and a reused PID has a different
            // process generation. No PTY write occurs inside tree/panes locks.
            if runtime
                .auto_answer_attempt
                .as_ref()
                .is_some_and(|attempt| Some(&attempt.identity) != classified_pane.identity.as_ref())
            {
                runtime.cancel_auto_answer_task();
                runtime.auto_answer_attempt = None;
            }
            if detection_config.auto_answer_interstitial_prompts && runtime.agent_input_available {
                if let (Some(key), Some(identity)) = (
                    classified_pane.interstitial_prompt_response,
                    classified_pane.identity.as_ref(),
                ) {
                    let attempts = match runtime.auto_answer_attempt.as_ref() {
                        None => Some(1),
                        Some(previous)
                            if previous.identity == *identity
                                && previous.key == key
                                && previous.phase == AutoAnswerPhase::RetryableZero
                                && previous.attempts < 2 =>
                        {
                            Some(previous.attempts + 1)
                        }
                        _ => None,
                    };
                    if let Some(attempts) = attempts {
                        let attempt = AutoAnswerAttempt {
                            identity: identity.clone(),
                            key,
                            attempts,
                            phase: AutoAnswerPhase::InFlight,
                        };
                        runtime.auto_answer_attempt = Some(attempt.clone());
                        pending_auto_answers.push(PendingAutoAnswer {
                            pane_id,
                            input: runtime.session.input_handle(),
                            input_gate: Arc::clone(&runtime.input_gate),
                            attempt,
                            settings_revision: detection_settings_revision,
                        });
                    }
                }
            }

            let became_fresh_agent_screen =
                classified_pane.is_fresh_agent_screen && !runtime.is_showing_fresh_agent_screen;
            runtime.is_showing_fresh_agent_screen = classified_pane.is_fresh_agent_screen;
            if became_fresh_agent_screen {
                // Splash text can survive an acknowledged initial prompt.
                // It warrants a history check, not revocation of exact input
                // evidence or an asserted conversation transition.
                pending_empty_title_checks.push(pane_id);
            }
            if classified_pane.pending_generated_session_id.is_some()
                && detected_agent_class
                    .as_ref()
                    .is_some_and(|class| *class != ilium_core::AgentClass::Claude)
            {
                runtime.pending_generated_session_id = None;
            }
            let session_belongs_to_different_class = runtime.session_id.is_some()
                && runtime.session_agent_class.is_some()
                && detected_agent_class.is_some()
                && runtime.session_agent_class != detected_agent_class;
            let owning_process_changed_without_reverification = runtime.session_id.is_some()
                && classified_pane.identity.as_ref().is_some_and(|identity| {
                    classified_pane.session_identity_changed
                        || Some(identity.pid) != runtime.session_process_id
                        || Some(identity.started_at_unix_seconds)
                            != runtime.session_process_started_at_unix_seconds
                })
                && discovered_session_ids
                    .get(&pane_id)
                    .map(|discovered| &discovered.session_id)
                    != runtime.session_id.as_ref();
            // A duplicate that appeared while evidence was running exists only
            // in `current_ambiguous`; the captured set alone would keep it.
            let session_is_ambiguously_claimed =
                runtime.session_id.as_ref().is_some_and(|session_id| {
                    captured_ambiguous_session_ids.contains(session_id)
                        || current_ambiguous.contains(session_id)
                });
            let should_clear_session_id = session_identity_is_stale(
                runtime.is_session_identity_invalidated,
                session_belongs_to_different_class,
                owning_process_changed_without_reverification,
                session_is_ambiguously_claimed,
            );
            let mut session_was_cleared = false;
            let mut cleared_session_id = None;
            if should_clear_session_id && runtime.session_id.is_some() {
                cleared_session_id = runtime.session_id.clone();
                if session_is_ambiguously_claimed {
                    runtime.invalidated_session_id = runtime.session_id.clone();
                    runtime.is_session_identity_invalidated = true;
                }
                runtime.session_id = None;
                runtime.session_transcript_path = None;
                runtime.session_process_identity_inode = None;
                runtime.session_process_identity = None;
                session_was_cleared = true;
                runtime.title_generation = runtime.title_generation.saturating_add(1);
                runtime.session_agent_class = None;
                if !runtime.is_session_identity_invalidated {
                    runtime.session_process_id = None;
                    runtime.session_process_started_at_unix_seconds = None;
                }
                state.request_snapshot_save();
                state.broadcast(ServerEvent::PaneSessionIdCleared {
                    pane_id,
                    title_generation: runtime.title_generation,
                });
                runtime.authored_title_receipt = None;
            }

            let mut newly_resolved_session = None;
            // Evidence gathered before a session command can still name the
            // identity that command just invalidated; re-check the quarantine
            // now that the live runtime is locked.
            let discovered_session = discovered_session_ids.get(&pane_id).filter(|discovered| {
                !(runtime.is_session_identity_invalidated
                    && runtime.invalidated_session_id.as_ref() == Some(&discovered.session_id)
                    && classified_pane
                        .identity
                        .as_ref()
                        .is_some_and(|identity| Some(identity.pid) == runtime.session_process_id))
            });
            if let Some(discovered) = discovered_session {
                let process_identity = discovery_snapshots
                    .get(&pane_id)
                    .and_then(Option::as_ref)
                    .and_then(|snapshot| snapshot.process_identity.clone());
                let process_identity_inode = process_identity
                    .as_ref()
                    .and_then(|identity| identity.pidfs_inode());
                let session_id = &discovered.session_id;
                if runtime.session_id.as_ref() != Some(session_id) {
                    let invalidated_session_id = runtime.invalidated_session_id.clone();
                    let correlation_id = runtime.pending_session_transition_correlation_id.take();
                    runtime.session_id = Some(session_id.clone());
                    runtime.session_transcript_path = discovered.transcript_path.clone();
                    runtime.session_process_identity_inode = process_identity_inode;
                    runtime.session_process_identity = process_identity.clone();
                    runtime.session_agent_class = detected_agent_class.clone();
                    runtime.session_process_id = classified_pane
                        .identity
                        .as_ref()
                        .map(|identity| identity.pid);
                    runtime.session_process_started_at_unix_seconds = classified_pane
                        .identity
                        .as_ref()
                        .map(|identity| identity.started_at_unix_seconds);
                    runtime.is_session_identity_invalidated = false;
                    runtime.invalidated_session_id = None;
                    runtime.pending_generated_session_id = None;
                    newly_resolved_session =
                        Some((session_id.clone(), invalidated_session_id, correlation_id));
                    state.request_snapshot_save();
                    state.broadcast(ServerEvent::PaneSessionIdResolved {
                        pane_id,
                        session_id: session_id.clone(),
                        process_id: runtime.session_process_id,
                        process_identity_inode: runtime.session_process_identity_inode,
                        title_generation: runtime.title_generation,
                        transcript_path: runtime.session_transcript_path.clone(),
                    });
                } else {
                    let previous_process_id = runtime.session_process_id;
                    let previous_process_start = runtime.session_process_started_at_unix_seconds;
                    let previous_process_identity_inode = runtime.session_process_identity_inode;
                    let previous_transcript_path = runtime.session_transcript_path.clone();
                    runtime.session_transcript_path = discovered.transcript_path.clone();
                    runtime.session_process_identity_inode = process_identity_inode;
                    runtime.session_process_identity = process_identity;
                    runtime.session_agent_class = detected_agent_class;
                    runtime.session_process_id = classified_pane
                        .identity
                        .as_ref()
                        .map(|identity| identity.pid);
                    runtime.session_process_started_at_unix_seconds = classified_pane
                        .identity
                        .as_ref()
                        .map(|identity| identity.started_at_unix_seconds);
                    if classified_pane.session_identity_changed {
                        runtime.title_generation = runtime.title_generation.saturating_add(1);
                    }
                    if runtime.session_process_id != previous_process_id
                        || runtime.session_process_started_at_unix_seconds != previous_process_start
                        || runtime.session_process_identity_inode != previous_process_identity_inode
                        || runtime.session_transcript_path != previous_transcript_path
                        || classified_pane.session_identity_changed
                        || process_was_replaced
                    {
                        state.request_snapshot_save();
                        state.broadcast(ServerEvent::PaneSessionIdResolved {
                            pane_id,
                            session_id: session_id.clone(),
                            process_id: runtime.session_process_id,
                            process_identity_inode: runtime.session_process_identity_inode,
                            title_generation: runtime.title_generation,
                            transcript_path: runtime.session_transcript_path.clone(),
                        });
                    }
                }
            }

            let debug_context = AgentDebugContext {
                class: classified_pane
                    .identity
                    .as_ref()
                    .map(|identity| identity.class.clone()),
                activity: status_activity(&new_status),
                process_id: classified_pane
                    .identity
                    .as_ref()
                    .map(|identity| identity.pid),
                session_id: runtime.session_id.clone(),
                title_generation: runtime.title_generation,
            };
            if let Some(phases) = session_discovery_traces.get(&pane_id) {
                let project_cwd = pane_cwds.get(&pane_id).unwrap_or(&state.session_cwd);
                let exclusion_details = session_discovery_exclusions
                    .get(&pane_id)
                    .filter(|details| !details.is_empty())
                    .map_or_else(|| "none".to_string(), |details| details.join("\n"));
                let mut discovery_fields = vec![
                    AgentDebugField::plain(
                        "Provider under check",
                        classified_pane.identity.as_ref().map_or_else(
                            || "none".to_string(),
                            |identity| agent_class_name(&identity.class).to_string(),
                        ),
                    ),
                    AgentDebugField::plain(
                        "Agent PID under check",
                        classified_pane.identity.as_ref().map_or_else(
                            || "unavailable".to_string(),
                            |identity| identity.pid.to_string(),
                        ),
                    ),
                    AgentDebugField::plain(
                        "Canonical project boundary",
                        project_cwd.display().to_string(),
                    ),
                    AgentDebugField::sensitive(
                        "Session ID before check",
                        session_id_before_check
                            .clone()
                            .unwrap_or_else(|| "none".to_string()),
                    ),
                    AgentDebugField::plain(
                        "Owning PID before check",
                        session_process_id_before_check.map_or_else(
                            || "none".to_string(),
                            |process_id| process_id.to_string(),
                        ),
                    ),
                    AgentDebugField::plain(
                        "Identity invalidated before check",
                        identity_was_invalidated_before_check.to_string(),
                    ),
                    AgentDebugField::sensitive(
                        "Invalidated session ID",
                        invalidated_session_id_before_check
                            .clone()
                            .unwrap_or_else(|| "none".to_string()),
                    ),
                    AgentDebugField::sensitive("Excluded session IDs", exclusion_details),
                ];
                discovery_fields.extend(phases.iter().map(|phase| {
                    AgentDebugField::plain(
                        format!("Phase: {}", sentence_case(phase.phase)),
                        format!("{}: {}", sentence_case(phase.outcome), phase.detail),
                    )
                }));
                discovery_fields.push(AgentDebugField::sensitive(
                    "Session ID after check",
                    runtime
                        .session_id
                        .clone()
                        .unwrap_or_else(|| "none".to_string()),
                ));
                let did_resolve = discovered_session_ids.contains_key(&pane_id);
                pending_debug_events.push((
                    pane_id,
                    AgentDebugSource::SessionDiscovery,
                    debug_context.clone(),
                    AgentDebugEventDraft {
                        severity: if did_resolve {
                            AgentDebugSeverity::Success
                        } else {
                            AgentDebugSeverity::Information
                        },
                        kind: AgentDebugEventKind::SessionDiscovery,
                        summary: if did_resolve {
                            "Session discovery selected a project-verified identity".to_string()
                        } else {
                            "Session discovery found no admissible identity".to_string()
                        },
                        fields: discovery_fields,
                        correlation_id: transition_correlation_id_before_check,
                        metadata: Default::default(),
                    },
                ));
            }
            let mut detection_fields = vec![
                AgentDebugField::plain(
                    "Agent identity decision",
                    explain_identity_decision(
                        classified_pane.identity.as_ref(),
                        classified_pane.shell_pid,
                    ),
                ),
                AgentDebugField::plain(
                    "Activity decision",
                    explain_activity_decision(
                        &raw_status,
                        &new_status,
                        classified_pane.activity_evidence,
                        runtime.pending_idle_confirmation,
                    ),
                ),
                AgentDebugField::plain(
                    "Goal decision",
                    explain_goal_decision(
                        &new_status,
                        classified_pane.goal_evidence,
                        classified_pane.goal_was_retained,
                    ),
                ),
                AgentDebugField::plain(
                    "Session identity decision",
                    explain_session_decision(
                        classified_pane.identity.as_ref(),
                        runtime.session_id.as_deref(),
                    ),
                ),
                AgentDebugField::plain(
                    "Applied pane state",
                    describe_pane_status(
                        &new_status,
                        &runtime.progress_reports(),
                        tree.get(pane_id).is_some_and(|node| {
                            matches!(
                                &node.kind,
                                ilium_core::NodeKind::Pane {
                                    scheduled_input: Some(_),
                                    ..
                                }
                            )
                        }),
                    ),
                ),
            ];
            if let Some(line) = classified_pane.activity_evidence_line.as_deref() {
                detection_fields.push(AgentDebugField::sensitive(
                    "Matched activity evidence",
                    normalize_dynamic_terminal_evidence(line),
                ));
            }
            if let Some(line) = classified_pane.goal_evidence_line.as_deref() {
                detection_fields.push(AgentDebugField::sensitive(
                    "Matched goal evidence",
                    normalize_dynamic_terminal_evidence(line),
                ));
            }
            if let Some(rule) = classified_pane.goal_evidence_rule {
                detection_fields.push(AgentDebugField::plain(
                    "Matched goal predicate",
                    rule.description(),
                ));
            }
            let was_agent = matches!(previous_status.as_ref(), Some(PaneStatus::Agent(..)));
            if classified_pane.identity.is_some() || was_agent {
                pending_debug_events.push((
                    pane_id,
                    AgentDebugSource::Detector,
                    debug_context.clone(),
                    AgentDebugEventDraft::information(
                        AgentDebugEventKind::DetectionCycle,
                        detection_summary(&new_status, classified_pane.identity.as_ref()),
                    )
                    .with_fields(detection_fields),
                ));
            }
            if session_was_cleared {
                let mut reasons = Vec::new();
                if session_belongs_to_different_class {
                    reasons.push("a different agent provider now owns the pane");
                }
                if owning_process_changed_without_reverification {
                    reasons.push("the agent process changed without re-verifying the session");
                }
                if session_is_ambiguously_claimed {
                    reasons.push("more than one pane claimed the same session");
                }
                pending_debug_events.push((
                    pane_id,
                    AgentDebugSource::SessionDiscovery,
                    debug_context.clone(),
                    AgentDebugEventDraft {
                        severity: AgentDebugSeverity::Warning,
                        kind: AgentDebugEventKind::SessionCleared,
                        summary: "Stale agent session ownership was cleared".to_string(),
                        fields: vec![
                            AgentDebugField::plain(
                                "Why it was cleared",
                                format!(
                                    "The session became unsafe to keep because {}.",
                                    reasons.join(" and ")
                                ),
                            ),
                            AgentDebugField::sensitive(
                                "Session ID before clearing",
                                cleared_session_id.unwrap_or_else(|| "unavailable".to_string()),
                            ),
                        ],
                        correlation_id: None,
                        metadata: Default::default(),
                    },
                ));
            }
            if let Some((session_id, invalidated_session_id, correlation_id)) =
                newly_resolved_session
            {
                pending_empty_title_checks.push(pane_id);
                let acceptance_reason = session_discovery_traces
                    .get(&pane_id)
                    .and_then(|phases| {
                        phases
                            .iter()
                            .find(|phase| phase.outcome == "resolved" && phase.phase != "overall result")
                    })
                    .map_or_else(
                        || "provider, process, transcript, and project ownership checks all accepted it".to_string(),
                        |phase| phase.detail.clone(),
                    );
                pending_debug_events.push((
                    pane_id,
                    AgentDebugSource::SessionDiscovery,
                    debug_context.clone(),
                    AgentDebugEventDraft {
                        severity: AgentDebugSeverity::Success,
                        kind: AgentDebugEventKind::SessionResolved,
                        summary: "Project-verified agent session resolved".to_string(),
                        fields: vec![
                            AgentDebugField::sensitive("Accepted session ID", session_id),
                            AgentDebugField::sensitive(
                                "Replaced invalidated session ID",
                                invalidated_session_id.unwrap_or_else(|| "none".to_string()),
                            ),
                            AgentDebugField::plain("Why it was accepted", acceptance_reason),
                        ],
                        correlation_id,
                        metadata: Default::default(),
                    },
                ));
            }

            let detection_evidence = pane_detection_evidence(DetectionEvidenceInputs {
                observed_at_unix_millis: classified_pane.observed_at_unix_millis,
                stale_after_millis: detection_stale_after_millis(
                    runtime.detection_schedule.current_interval,
                ),
                identity: classified_pane.identity.as_ref(),
                shell_pid: classified_pane.shell_pid,
                raw_status: &raw_status,
                applied_status: &new_status,
                activity_evidence: classified_pane.activity_evidence,
                activity_line: classified_pane.activity_evidence_line.as_deref(),
                goal_evidence: classified_pane.goal_evidence,
                goal_rule: classified_pane.goal_evidence_rule,
                goal_pattern: classified_pane.goal_evidence_pattern,
                goal_line: classified_pane.goal_evidence_line.as_deref(),
                goal_owner: runtime.confirmed_goal_owner.as_ref(),
                goal_was_retained: classified_pane.goal_was_retained,
                is_parked_on_monitor,
                pending_idle_confirmation: runtime.pending_idle_confirmation,
            });
            let evidence_changed = runtime.detection_evidence.as_ref() != Some(&detection_evidence);

            if previous_status.as_ref() == Some(&new_status) {
                if evidence_changed {
                    runtime.detection_evidence = Some(detection_evidence.clone());
                    pending_detection_evidence.push((pane_id, detection_evidence));
                }
                continue;
            }
            if matches!(
                (previous_status.as_ref(), &new_status),
                (Some(PaneStatus::PlainShell), PaneStatus::Agent(..))
                    | (Some(PaneStatus::Agent(..)), PaneStatus::PlainShell)
            ) {
                if let Some(tracker) = &mut runtime.shell_command_tracker {
                    tracker.reset_pending_line();
                }
            }

            let (pane_name_before_update, short_pane_name_before_update) = tree
                .get(pane_id)
                .map(|node| (Some(node.name.clone()), node.short_name.clone()))
                .unwrap_or_default();

            if let Err(error) = tree.set_pane_status(pane_id, new_status.clone()) {
                // A pane present in the registry but missing from the tree
                // would be an invariant violation elsewhere (both are
                // always updated together on create/close); log and skip
                // rather than letting one inconsistent entry stop every
                // other pane's status update this tick.
                tracing::error!("detection loop: pane {pane_id:?} status update rejected: {error}");
                continue;
            }
            if previous_status
                .as_ref()
                .and_then(PaneStatus::agent_state)
                .map(|agent| agent.turn)
                != new_status.agent_state().map(|agent| agent.turn)
            {
                runtime.invalidate_detection_completion();
            }
            runtime.detection_evidence = Some(detection_evidence.clone());
            match tree.record_node_activity(pane_id) {
                Ok(update) => pending_activity_updates.push((pane_id, update)),
                Err(error) => tracing::error!(
                    "detection loop: pane {pane_id:?} activity update rejected: {error}"
                ),
            }

            // Queued only once the status update actually took -- a
            // rejected `set_pane_status` above (a stale/inconsistent
            // registry entry) must never fire a notification for a
            // transition that didn't actually happen.
            if notification_settings.is_enabled(NotificationEvent::AgentFinished)
                && notifications::is_finished_signal_transition(
                    previous_signals.as_ref(),
                    &new_signals,
                )
            {
                pending_notifications.push(PendingNotification::from_pane_titles(
                    state.session_name.clone(),
                    pane_name_before_update.clone().unwrap_or_default(),
                    short_pane_name_before_update.clone(),
                ));
            }
            if notification_settings.is_enabled(NotificationEvent::ApprovalRequired)
                && ilium_sound::event_for_signals(previous_signals.as_ref(), &new_signals)
                    == Some(ilium_sound::SoundEvent::ApprovalRequired)
            {
                pending_notifications.push(PendingNotification::approval_from_pane_titles(
                    state.session_name.clone(),
                    pane_name_before_update.clone().unwrap_or_default(),
                    short_pane_name_before_update,
                ));
            }

            if is_agent_finished_transition(previous_status.as_ref(), &new_status) {
                completed_pane_ids.push(pane_id);
            }
            if matches!(
                previous_status.as_ref().and_then(status_activity),
                Some(AgentActivity::Working)
            ) && matches!(
                status_activity(&new_status),
                Some(AgentActivity::Idle | AgentActivity::Done)
            ) && tree.pane_workspace(pane_id).is_some()
            {
                let _ = state.queue_full_git_status(pane_id);
            }

            if let Some(event) =
                ilium_sound::event_for_signals(previous_signals.as_ref(), &new_signals)
            {
                if sound_settings.events.is_enabled(event) {
                    match state.sound_requests.prepare(
                        &sound_settings,
                        Some(event),
                        pane_name_before_update.as_deref(),
                    ) {
                        Ok(request) => pending_sounds.push(request),
                        Err(reason) => tracing::warn!(
                            ?reason,
                            "agent sound preparation refused before allocation"
                        ),
                    }
                }
            }

            state.broadcast(ServerEvent::PaneDetectedStateChanged {
                pane_id,
                status: new_status,
                evidence: detection_evidence,
            });
        }
    }
    drop(current_detection_settings);

    for pending in pending_auto_answers {
        let pane_id = pending.pane_id;
        let expected_input = pending.input.clone();
        let expected_attempt = pending.attempt.clone();
        let mut panes = state.panes.write().await;
        if let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pane_id) {
            if runtime.session.input_handle().same_session(&expected_input)
                && runtime.auto_answer_attempt.as_ref() == Some(&expected_attempt)
            {
                // Spawn and transfer ownership without an intervening await;
                // cancelling the detector can never detach this task.
                let task = tokio::spawn(deliver_auto_answer(Arc::clone(state), pending));
                runtime.set_auto_answer_task(task);
            }
        }
    }

    for (pane_id, update) in pending_activity_updates {
        crate::ipc::handlers::publish_node_activity_update(state, pane_id, update);
    }

    for (pane_id, source, context, event) in pending_debug_events {
        let _ =
            crate::agent_debug::record_with_context(state, pane_id, source, context, event).await;
    }

    for (pane_id, evidence) in pending_detection_evidence {
        state.broadcast(ServerEvent::PaneDetectionEvidenceChanged { pane_id, evidence });
    }

    for (pane_id, title_generation) in pending_title_clears {
        state.broadcast(ServerEvent::PaneSessionTitleCleared {
            pane_id,
            title_generation,
        });
    }

    // Slow general-bank title reads and durable prompt writes must never
    // serialize the next background observation. Each pane owns one bounded,
    // coalescing actor, cancelled with its agent/runtime ownership.
    {
        let mut panes = state.panes.write().await;
        let effect_panes: std::collections::HashSet<_> = pending_empty_title_checks
            .iter()
            .chain(completed_pane_ids.iter())
            .copied()
            .collect();
        for pane_id in effect_panes {
            if let Some(PaneResource::Terminal(runtime)) = panes.get_mut(&pane_id) {
                runtime.request_detection_effects(
                    state,
                    pane_id,
                    pending_empty_title_checks.contains(&pane_id),
                    completed_pane_ids.contains(&pane_id),
                );
            }
        }
    }

    for pending in pending_notifications {
        notifications::send(&notification_execution, pending);
    }
    for pending in pending_sounds {
        sounds::enqueue_prepared(state, pending);
    }

    Ok(())
}

fn status_activity(status: &PaneStatus) -> Option<AgentActivity> {
    status.agent_state().map(AgentState::activity)
}

fn detection_summary(
    status: &PaneStatus,
    identity: Option<&ilium_detect::AgentIdentity>,
) -> String {
    let Some(identity) = identity else {
        return "No supported agent process is currently detected".to_string();
    };
    let activity = status_activity(status)
        .map(activity_name)
        .unwrap_or("not evaluated");
    let goal = if status
        .agent_state()
        .is_some_and(|agent| agent.goal.is_some())
    {
        " with an active goal"
    } else {
        ""
    };
    format!(
        "Detected {} (process {}) and classified it as {activity}{goal}",
        agent_class_name(&identity.class),
        identity.pid,
    )
}

fn explain_identity_decision(
    identity: Option<&ilium_detect::AgentIdentity>,
    shell_pid: Option<u32>,
) -> String {
    let shell_process = shell_pid.map_or_else(
        || "an unavailable pane-shell process".to_string(),
        |process_id| format!("pane-shell process {process_id}"),
    );
    let Some(identity) = identity else {
        return format!(
            "No known agent executable was found in the process tree below {shell_process}."
        );
    };
    let process_position = if identity.process_tree_depth == 0 {
        "the process launched directly by the pane".to_string()
    } else {
        format!(
            "{} process-tree edge(s) below the pane shell",
            identity.process_tree_depth
        )
    };
    format!(
        "{} was selected because executable \"{}\" at process {} (started at Unix second {}) matched registry signature \"{}\"; it is {process_position} below {shell_process}.",
        agent_class_name(&identity.class),
        identity.process_name,
        identity.pid,
        identity.started_at_unix_seconds,
        identity.matched_signature,
    )
}

struct DetectionEvidenceInputs<'a> {
    observed_at_unix_millis: u64,
    stale_after_millis: u64,
    identity: Option<&'a ilium_detect::AgentIdentity>,
    shell_pid: Option<u32>,
    raw_status: &'a PaneStatus,
    applied_status: &'a PaneStatus,
    activity_evidence: Option<ilium_detect::ActivityEvidence>,
    activity_line: Option<&'a str>,
    goal_evidence: Option<ilium_detect::GoalEvidence>,
    goal_rule: Option<ilium_detect::GoalEvidenceRule>,
    goal_pattern: Option<&'a str>,
    goal_line: Option<&'a str>,
    goal_owner: Option<&'a ConfirmedGoalOwner>,
    goal_was_retained: bool,
    is_parked_on_monitor: bool,
    pending_idle_confirmation: bool,
}

/// Builds the small always-on provenance channel from the same classification
/// and state transition that set the tree status. Optional debug recording
/// consumes these facts too, but is not required for a hover explanation.
fn pane_detection_evidence(input: DetectionEvidenceInputs<'_>) -> PaneDetectionEvidence {
    let identity = Some(DetectionReason {
        rule: input.identity.map_or_else(
            || "No registered agent process found below the pane shell".to_string(),
            |identity| {
                format!(
                    "Process name contains registered signature «{}»",
                    identity.matched_signature
                )
            },
        ),
        observed: input.identity.map(|identity| identity.process_name.clone()),
        context: explain_identity_decision(input.identity, input.shell_pid),
    });
    let activity = input.activity_evidence.map(|evidence| {
        let mut context = explain_activity_decision(
            input.raw_status,
            input.applied_status,
            Some(evidence),
            input.pending_idle_confirmation,
        );
        if input.is_parked_on_monitor {
            context.push_str(" A live monitor suppressed Done promotion, so the agent is parked.");
        }
        DetectionReason {
            rule: evidence.description().to_string(),
            observed: input.activity_line.map(str::to_string),
            context,
        }
    });
    let goal = match input.applied_status {
        PaneStatus::Agent(agent) if agent.goal.is_some() => {
            let rule = if input.goal_was_retained {
                input.goal_owner.and_then(|owner| owner.evidence_rule)
            } else {
                input.goal_rule
            };
            let pattern = if input.goal_was_retained {
                input.goal_owner.and_then(|owner| owner.evidence_pattern)
            } else {
                input.goal_pattern
            };
            let observed = if input.goal_was_retained {
                input
                    .goal_owner
                    .and_then(|owner| owner.evidence_line.clone())
            } else {
                input.goal_line.map(str::to_string)
            };
            Some(DetectionReason {
                rule: rule.map_or_else(
                    || "Provider goal state was retained without a currently visible confirming row".to_string(),
                    |rule| match pattern {
                        Some(pattern) => format!("{}; literal marker «{pattern}»", rule.description()),
                        None => rule.description().to_string(),
                    },
                ),
                observed,
                context: explain_goal_decision(
                    input.applied_status,
                    input.goal_evidence,
                    input.goal_was_retained,
                ),
            })
        }
        _ => None,
    };
    PaneDetectionEvidence {
        observed_at_unix_millis: input.observed_at_unix_millis,
        stale_after_millis: input.stale_after_millis,
        applied_status: input.applied_status.clone(),
        identity,
        activity,
        goal,
    }
}

fn explain_activity_decision(
    raw_status: &PaneStatus,
    applied_status: &PaneStatus,
    evidence: Option<ilium_detect::ActivityEvidence>,
    pending_idle_confirmation: bool,
) -> String {
    let Some(applied_activity) = status_activity(applied_status) else {
        return "Activity was not evaluated because no agent process was detected.".to_string();
    };
    let raw_activity = status_activity(raw_status).unwrap_or(applied_activity);
    let evidence_explanation = match evidence {
        Some(ilium_detect::ActivityEvidence::InterruptMarker) => {
            "the visible terminal contains the agent's explicit interrupt hint"
        }
        Some(ilium_detect::ActivityEvidence::GenericLiveStatus) => {
            "the visible terminal contains a live status line with an ellipsis and elapsed-time token"
        }
        Some(ilium_detect::ActivityEvidence::ClaudeLiveStatus) => {
            "Claude Code's visible terminal contains its live ellipsis-and-elapsed-time status line"
        }
        Some(ilium_detect::ActivityEvidence::CodexLiveStatus) => {
            "Codex's visible terminal contains a present-tense working status with an elapsed-time token"
        }
        Some(ilium_detect::ActivityEvidence::BackgroundWait) => {
            "the visible terminal says the agent is waiting for background agents or tasks"
        }
        Some(ilium_detect::ActivityEvidence::BackgroundTaskWait) => {
            "the visible terminal shows a background task is still running after the turn finished"
        }
        Some(ilium_detect::ActivityEvidence::ConfirmationPrompt) => {
            "the visible terminal contains a yes/no confirmation question"
        }
        Some(ilium_detect::ActivityEvidence::SelectionPrompt) => {
            "the visible terminal contains an interactive selection menu or select/cancel footer"
        }
        Some(ilium_detect::ActivityEvidence::FolderTrustPrompt) => {
            "Claude Code is waiting for a folder trust decision"
        }
        Some(ilium_detect::ActivityEvidence::NoActiveMarker) => {
            "none of the visible-screen activity rules matched: no exact interrupt hint, provider live-status line, background-wait line, post-turn running suffix, yes/no confirmation, Claude folder-trust choice, or interactive selection menu"
        }
        None => "activity evidence was unavailable",
    };

    if raw_activity == AgentActivity::Idle && pending_idle_confirmation {
        return format!(
            "{} — {evidence_explanation}. This first Idle sample is provisional; the preceding active turn stays visible until a second consecutive Idle sample confirms completion.",
            sentence_case(activity_name(applied_activity))
        );
    }
    if raw_activity == AgentActivity::Idle && applied_activity == AgentActivity::Done {
        return format!(
            "Done — {evidence_explanation}. Consecutive Idle samples confirmed the prior active turn ended; ilium keeps that completion unread until pane focus/input or renewed activity acknowledges it."
        );
    }
    format!(
        "{} — {evidence_explanation}.",
        sentence_case(activity_name(applied_activity))
    )
}

fn explain_goal_decision(
    status: &PaneStatus,
    evidence: Option<ilium_detect::GoalEvidence>,
    goal_was_retained: bool,
) -> String {
    if status_activity(status).is_none() {
        return "Goal state was not evaluated because no agent process was detected.".to_string();
    }
    if goal_was_retained {
        return "Kept the prior goal phase — this frame had no decisive goal footer, but the exact same agent process and provider previously confirmed it. Transient redraws therefore do not clear it.".to_string();
    }
    match evidence {
        Some(ilium_detect::GoalEvidence::State(goal_state)) => format!(
            "{} — the provider's goal status row next to its composer reports this goal phase.",
            sentence_case(goal_state_name(goal_state))
        ),
        Some(ilium_detect::GoalEvidence::Inactive) => "Inactive — the provider's goal status row is visible and shows no goal, or the current turn reports that the goal was cleared.".to_string(),
        Some(ilium_detect::GoalEvidence::Unknown) => "Unknown — the provider's goal status row was not visible (overlay or redraw) and this exact agent process had no previously confirmed goal to retain; no goal icon is shown.".to_string(),
        None => "Goal evidence was unavailable.".to_string(),
    }
}

fn explain_session_decision(
    identity: Option<&ilium_detect::AgentIdentity>,
    session_id: Option<&str>,
) -> String {
    let Some(identity) = identity else {
        return "No session identity was evaluated because no agent process was detected."
            .to_string();
    };
    match session_id {
        Some(session_id) => format!(
            "Verified session \"{session_id}\" belongs to the same {} process {} and canonical project.",
            agent_class_name(&identity.class),
            identity.pid,
        ),
        None => "No session ID was accepted. ilium requires exact process ownership plus a provider transcript that verifies this canonical project; the checks below show where resolution stopped.".to_string(),
    }
}

fn describe_pane_status(
    status: &PaneStatus,
    progress: &[ilium_core::PaneProgress],
    has_scheduled_input: bool,
) -> String {
    let state = match status {
        PaneStatus::PlainShell => "Plain shell; no agent badge is applied.".to_string(),
        PaneStatus::AgentUnavailable(recovery) => format!(
            "{} historical agent; {}. {}",
            agent_class_name(&recovery.last_known_state.class),
            recovery.availability.label(),
            recovery.availability.explanation(),
        ),
        PaneStatus::Agent(agent) => match agent.goal {
            Some(goal) => format!(
                "{} agent; activity is {}; {} goal badge shown{}.",
                agent_class_name(&agent.class),
                activity_name(agent.activity()),
                goal_state_name(goal),
                if agent.completion_unread {
                    "; completion unread"
                } else {
                    ""
                },
            ),
            None => format!(
                "{} agent; activity is {}; no active goal badge{}.",
                agent_class_name(&agent.class),
                activity_name(agent.activity()),
                if agent.completion_unread {
                    "; completion unread"
                } else {
                    ""
                },
            ),
        },
        PaneStatus::Editor { .. } => "Editor pane; agent detection does not apply.".to_string(),
        PaneStatus::Board => "Board pane; agent detection does not apply.".to_string(),
    };
    let signals = ilium_core::project_pane_signals(status, progress, has_scheduled_input, None);
    format!(
        "{state} Projected objective {}: {:?}; projected now {}: {:?}.",
        signals.objective_rule, signals.objective, signals.now_rule, signals.now
    )
}

fn agent_class_name(class: &ilium_core::AgentClass) -> &str {
    match class {
        ilium_core::AgentClass::Claude => "Claude Code",
        ilium_core::AgentClass::Codex => "Codex",
        ilium_core::AgentClass::Antigravity => "Antigravity",
        ilium_core::AgentClass::Other(name) => name.as_str(),
    }
}

const fn goal_state_name(goal_state: ilium_core::GoalState) -> &'static str {
    match goal_state {
        ilium_core::GoalState::Active => "active",
        ilium_core::GoalState::Paused => "paused",
        ilium_core::GoalState::Blocked => "blocked",
        ilium_core::GoalState::UsageLimited => "usage limited",
        ilium_core::GoalState::Reached => "reached",
    }
}

const fn activity_name(activity: AgentActivity) -> &'static str {
    match activity {
        AgentActivity::Working => "working",
        AgentActivity::WaitingApproval => "waiting for your approval",
        AgentActivity::WaitingBackground => "waiting for background work",
        AgentActivity::BackgroundTaskStillRunning => "a background task is still finishing up",
        AgentActivity::Idle => "idle",
        AgentActivity::Done => "done",
    }
}

/// Replaces volatile counters inside a matched terminal-chrome excerpt. The
/// evidence shape remains visible, but an elapsed-time/token counter increasing
/// alone cannot turn the next one-second poll into a new durable event.
fn normalize_dynamic_terminal_evidence(line: &str) -> String {
    let mut normalized = String::new();
    let mut inside_number = false;
    for character in line.chars() {
        if character.is_ascii_digit() {
            if !inside_number {
                normalized.push_str("<number>");
                inside_number = true;
            }
        } else {
            inside_number = false;
            normalized.push(character);
        }
    }
    normalized
}

fn sentence_case(value: &str) -> String {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    first.to_uppercase().chain(characters).collect()
}

fn claude_session_record_requires_rediscovery(bound: Option<&str>, current: Option<&str>) -> bool {
    current.is_some_and(|session_id| Some(session_id) != bound)
}

fn cached_session_owner_changed(
    previous: Option<u64>,
    current: Option<u64>,
    retained_is_current: Option<bool>,
) -> bool {
    previous.is_some_and(|previous| current != Some(previous) || retained_is_current != Some(true))
}

/// Returns whether existing transcript ownership remains conclusive enough
/// to avoid repeated command/cwd refreshes and `/proc/<pid>/fd` scans.
fn session_owner_is_stable(
    session_id: Option<&str>,
    session_agent_class: Option<&ilium_core::AgentClass>,
    session_process_id: Option<u32>,
    session_process_started_at_unix_seconds: Option<u64>,
    is_invalidated: bool,
    identity: &ilium_detect::AgentIdentity,
    ambiguous_session_ids: &std::collections::HashSet<String>,
) -> bool {
    session_id.is_some()
        && session_agent_class == Some(&identity.class)
        && session_process_id == Some(identity.pid)
        && session_process_started_at_unix_seconds == Some(identity.started_at_unix_seconds)
        && !is_invalidated
        && !session_id.is_some_and(|session_id| ambiguous_session_ids.contains(session_id))
}

fn is_agent_finished_transition(previous: Option<&PaneStatus>, next: &PaneStatus) -> bool {
    previous.is_some_and(|previous| {
        previous.agent_state().is_some_and(|previous| {
            previous.turn == AgentTurn::Working
                && next
                    .agent_state()
                    .is_some_and(|next| next.turn == AgentTurn::Idle && next.completion_unread)
        })
    })
}

#[cfg(test)]
mod stopped_agent_recovery_tests {
    use super::*;
    use ilium_core::AgentClass;

    #[test]
    fn agent_disappearance_preserves_recovery_identity_without_completion() {
        let previous = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        let owner = AgentProcessKey {
            class: AgentClass::Codex,
            process_id: 42,
            started_at_unix_seconds: 1,
        };
        let result = unavailable_agent_status(
            Some(&previous),
            Some(&owner),
            AgentAvailability::Unverified,
            Some("session-a"),
            Some("exact last prompt"),
            false,
            None,
        );
        assert!(result.agent_state().is_none());
        let recovered = result
            .agent_recovery()
            .expect("historical agent identity remains");
        assert_eq!(recovered.last_known_state.class, AgentClass::Codex);
        assert_eq!(recovered.session_id.as_deref(), Some("session-a"));
        assert_eq!(recovered.last_prompt.as_deref(), Some("exact last prompt"));
        assert!(!recovered.last_known_state.completion_unread);
    }
}

#[cfg(test)]
mod prompt_queue_transition_tests {
    use super::*;
    use ilium_core::AgentClass;

    #[test]
    fn only_working_to_done_opens_the_prompt_queue_gate() {
        let working = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        let done = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None);
        let idle = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None);
        assert!(is_agent_finished_transition(Some(&working), &done));
        assert!(!is_agent_finished_transition(Some(&idle), &done));
        assert!(!is_agent_finished_transition(Some(&working), &idle));
    }
}

fn session_identity_is_stale(
    is_session_identity_invalidated: bool,
    session_belongs_to_different_class: bool,
    owning_process_changed_without_reverification: bool,
    session_is_ambiguously_claimed: bool,
) -> bool {
    is_session_identity_invalidated
        || session_belongs_to_different_class
        || owning_process_changed_without_reverification
        || session_is_ambiguously_claimed
}

/// Pulls `schedule.next_due` forward so the deadline-driven loop picks this
/// pane up immediately, or at the end of an active debounce window. Every
/// request advances `request_generation`, even when its deadline is coalesced,
/// so an in-flight classification can never overwrite a newer user request.
/// Called from
/// `ipc::handlers::handle_key_input` (Enter keypress) and
/// `handle_set_pane_focus` (a pane gaining or losing client focus), the
/// two triggers this crate treats as "the user just did something that
/// means this pane's status may be stale right now."
pub fn force_check(schedule: &mut crate::pane::DetectionSchedule, now: Instant) -> bool {
    schedule.request_generation = schedule.request_generation.wrapping_add(1);

    let requested_deadline = match schedule.last_forced {
        Some(last_forced) if now.saturating_duration_since(last_forced) < FORCE_CHECK_DEBOUNCE => {
            last_forced + FORCE_CHECK_DEBOUNCE
        }
        Some(_) | None => {
            schedule.last_forced = Some(now);
            now
        }
    };
    let previous_deadline = schedule.next_due;
    schedule.next_due = schedule.next_due.min(requested_deadline);
    schedule.next_due < previous_deadline
}

/// Pulls a slow-tier agent pane's next check forward after PTY output.
///
/// An agent can start a turn by itself (goal continuation, queued or scheduled
/// prompt, background-task notification, loop), so no keystroke reaches the
/// server to call [`force_check`]. Without this, such a pane is only seen at
/// its next idle tick (45 s by default) and a short turn can be missed whole.
/// Unlike `force_check` this does not advance `request_generation`: output is
/// not a user request, and an in-flight pass is as fresh as the output it saw.
/// Returns true when the deadline moved earlier, so the caller must notify the
/// detection loop.
pub fn wake_for_output(schedule: &mut crate::pane::DetectionSchedule, now: Instant) -> bool {
    if !schedule.wake_on_output {
        return false;
    }
    let requested_deadline = match schedule.last_output_wake {
        Some(last_wake) if now.saturating_duration_since(last_wake) < OUTPUT_WAKE_MIN_SPACING => {
            last_wake + OUTPUT_WAKE_MIN_SPACING
        }
        Some(_) | None => {
            schedule.last_output_wake = Some(now);
            now + OUTPUT_WAKE_DELAY
        }
    };
    let previous_deadline = schedule.next_due;
    schedule.next_due = schedule.next_due.min(requested_deadline);
    schedule.next_due < previous_deadline
}

/// True when the status is an agent in an active turn (or waiting on one),
/// which polls at the working tier instead of the idle tier.
fn is_active_agent_turn(status: &PaneStatus) -> bool {
    status.agent_state().is_some_and(|agent| {
        matches!(
            agent.turn,
            AgentTurn::Working
                | AgentTurn::WaitingSubagents
                | AgentTurn::Settling
                | AgentTurn::WaitingApproval
        )
    })
}

/// Whether output should wake this pane early: an agent that is between turns
/// and not focused (a focused pane already polls every second).
fn wakes_on_output(status: &PaneStatus, client_focused: bool) -> bool {
    !client_focused && status.agent_state().is_some() && !is_active_agent_turn(status)
}

/// One pure identity/screen reduction result. Goal ownership stays separate
/// from `PaneStatus` so the caller can persist it across inconclusive frames.
#[derive(Clone)]
pub(crate) struct IdentityClassification {
    status: PaneStatus,
    confirmed_goal_owner: Option<ConfirmedGoalOwner>,
    activity_evidence: Option<ilium_detect::ActivityEvidence>,
    activity_evidence_line: Option<String>,
    goal_evidence: Option<ilium_detect::GoalEvidence>,
    goal_evidence_line: Option<String>,
    goal_evidence_rule: Option<ilium_detect::GoalEvidenceRule>,
    goal_evidence_pattern: Option<&'static str>,
    goal_was_retained: bool,
}

#[derive(Clone)]
pub(crate) struct ScreenClassificationCache {
    screen_generation: u64,
    request_generation: u64,
    identity: Option<(u32, ilium_core::AgentClass)>,
    input_goal_owner: Option<ConfirmedGoalOwner>,
    classification: IdentityClassification,
    is_fresh_agent_screen: bool,
    interstitial_prompt_response: Option<&'static str>,
}

fn identity_key(
    identity: Option<&ilium_detect::AgentIdentity>,
) -> Option<(u32, ilium_core::AgentClass)> {
    identity.map(|identity| (identity.pid, identity.class.clone()))
}

fn reusable_screen_classification(
    cache: Option<&ScreenClassificationCache>,
    screen_generation: u64,
    request_generation: u64,
    identity: Option<&ilium_detect::AgentIdentity>,
    goal_owner: Option<&ConfirmedGoalOwner>,
) -> Option<ScreenClassificationCache> {
    cache
        .filter(|cache| {
            cache.screen_generation == screen_generation
                && cache.request_generation == request_generation
                && cache.identity == identity_key(identity)
                && cache.input_goal_owner.as_ref() == goal_owner
        })
        .cloned()
}

/// Combines an already-resolved process identity with the screen snapshot
/// captured only for that identified agent. Process-tree traversal remains
/// separate so plain shells never pay for a vt100 text allocation. Positive
/// and negative goal evidence update ownership; silence retains it only for
/// the exact same PID and provider class.
fn classify_identity(
    identity: Option<&ilium_detect::AgentIdentity>,
    screen_text: &str,
    previous_goal_owner: Option<&ConfirmedGoalOwner>,
) -> IdentityClassification {
    match identity {
        Some(identity) => {
            let activity_classification =
                ilium_detect::classify_activity_for_agent_detailed(&identity.class, screen_text);
            let turn = activity_classification.turn;
            let identity_owner = ConfirmedGoalOwner {
                process_id: identity.pid,
                process_started_at_unix_seconds: identity.started_at_unix_seconds,
                agent_class: identity.class.clone(),
                goal_state: ilium_core::GoalState::Active,
                evidence_line: None,
                evidence_rule: None,
                evidence_pattern: None,
            };
            let goal_classification =
                ilium_detect::goal_evidence_for_agent_detailed(&identity.class, screen_text);
            let goal_was_retained = goal_classification.evidence
                == ilium_detect::GoalEvidence::Unknown
                && previous_goal_owner.is_some_and(|owner| {
                    owner.process_id == identity_owner.process_id
                        && owner.process_started_at_unix_seconds
                            == identity_owner.process_started_at_unix_seconds
                        && owner.agent_class == identity_owner.agent_class
                });
            let confirmed_goal_owner = match goal_classification.evidence {
                ilium_detect::GoalEvidence::State(goal_state) => Some(ConfirmedGoalOwner {
                    goal_state,
                    evidence_line: goal_classification.matched_line.clone(),
                    evidence_rule: goal_classification.matched_rule,
                    evidence_pattern: goal_classification.matched_pattern,
                    ..identity_owner.clone()
                }),
                ilium_detect::GoalEvidence::Inactive => None,
                ilium_detect::GoalEvidence::Unknown
                    if previous_goal_owner.is_some_and(|owner| {
                        owner.process_id == identity_owner.process_id
                            && owner.process_started_at_unix_seconds
                                == identity_owner.process_started_at_unix_seconds
                            && owner.agent_class == identity_owner.agent_class
                    }) =>
                {
                    previous_goal_owner.cloned()
                }
                ilium_detect::GoalEvidence::Unknown => None,
            };
            let status = PaneStatus::Agent(AgentState {
                class: identity.class.clone(),
                turn,
                goal: confirmed_goal_owner.as_ref().map(|owner| owner.goal_state),
                completion_unread: false,
            });
            IdentityClassification {
                status,
                confirmed_goal_owner,
                activity_evidence: Some(activity_classification.evidence),
                activity_evidence_line: activity_classification.matched_line,
                goal_evidence: Some(goal_classification.evidence),
                goal_evidence_line: goal_classification.matched_line,
                goal_evidence_rule: goal_classification.matched_rule,
                goal_evidence_pattern: goal_classification.matched_pattern,
                goal_was_retained,
            }
        }
        None => IdentityClassification {
            status: PaneStatus::PlainShell,
            confirmed_goal_owner: None,
            activity_evidence: None,
            activity_evidence_line: None,
            goal_evidence: None,
            goal_evidence_line: None,
            goal_evidence_rule: None,
            goal_evidence_pattern: None,
            goal_was_retained: false,
        },
    }
}

/// Turns a raw, memory-less classification (`ilium_detect::classify_activity`
/// only ever returns `Working`/`WaitingBackground`/`WaitingApproval`/`Idle`
/// -- never `Done`, since it looks at nothing but the current screen text)
/// into the stateful activity this loop actually records: a pane that just
/// Resolves a raw detector result into the semantic agent state, then derives
/// the persisted/wire `PaneStatus`. One Idle sample after an active turn is
/// provisional; a second consecutive sample is needed before the bell/sound
/// becomes unread. Process replacement cannot inherit the prior turn.
/// Historical identity remains available when live composer ownership is
/// inconclusive. This does not turn disappearance into a crash diagnosis.
fn unavailable_agent_status(
    previous: Option<&PaneStatus>,
    process: Option<&AgentProcessKey>,
    availability: AgentAvailability,
    session_id: Option<&str>,
    last_prompt: Option<&str>,
    latest_prompt_unavailable: bool,
    signal_name: Option<&str>,
) -> PaneStatus {
    let Some(process) = process else {
        return PaneStatus::PlainShell;
    };
    let Some(last_known_state) = previous.and_then(PaneStatus::known_agent_state) else {
        return PaneStatus::PlainShell;
    };
    if last_known_state.class != process.class {
        return PaneStatus::PlainShell;
    }
    PaneStatus::AgentUnavailable(Box::new(AgentRecovery {
        last_known_state: last_known_state.clone(),
        process: process.clone(),
        availability,
        signal_name: matches!(
            availability,
            AgentAvailability::Exited(AgentExitOutcome::Signal)
        )
        .then(|| signal_name.map(str::to_owned))
        .flatten(),
        session_id: session_id.map(str::to_owned),
        last_prompt: (!latest_prompt_unavailable)
            .then(|| last_prompt.map(str::to_owned))
            .flatten(),
        previous_exact_prompt: latest_prompt_unavailable
            .then(|| last_prompt.map(str::to_owned))
            .flatten(),
        latest_prompt_unavailable,
    }))
}

fn settle_agent_status(
    raw: PaneStatus,
    previous: Option<&PaneStatus>,
    same_process: bool,
    live_monitor: bool,
    pending_idle_confirmation: &mut bool,
) -> PaneStatus {
    let Some(mut state) = AgentState::from_status(&raw) else {
        *pending_idle_confirmation = false;
        return raw;
    };
    let previous_state = same_process
        .then(|| previous.and_then(AgentState::from_status))
        .flatten()
        .filter(|previous| previous.class == state.class);

    if state.turn != AgentTurn::Idle || live_monitor {
        *pending_idle_confirmation = false;
        return state.into_status();
    }

    match previous_state {
        Some(previous) if previous.turn != AgentTurn::Idle && !*pending_idle_confirmation => {
            *pending_idle_confirmation = true;
            state.turn = previous.turn;
        }
        Some(previous) if previous.turn != AgentTurn::Idle => {
            *pending_idle_confirmation = false;
            state.completion_unread = true;
        }
        Some(previous) if previous.completion_unread => {
            *pending_idle_confirmation = false;
            state.completion_unread = true;
        }
        _ => {
            *pending_idle_confirmation = false;
        }
    }
    state.into_status()
}

/// The next poll interval for a pane just classified as `status`, per
/// ARCHITECTURE.md "Poll cadence": `Working`, `WaitingBackground`, and
/// `WaitingApproval` panes poll fast, everything else (idle, done, or no
/// agent detected at all) polls slow.
///
/// `WaitingApproval` and `WaitingBackground` deliberately share the fast
/// tier with `Working` rather than sitting in the slow one with
/// genuinely-static states: both are states most likely to change within
/// seconds (the user answers, or the background subagents finish), and
/// both are states a single mis-firing classification on one transient
/// screen (e.g. a numbered list in an agent's own prose that briefly
/// resembles a selection menu) is most disruptive to leave stale in -- see
/// `ilium-detect::classify_activity`'s heuristics, which only look at
/// *current* screen text and have no memory of their own past verdicts.
/// Fast-repolling means either case self-corrects within one
/// `working_poll_interval`, not up to a full `idle_poll_interval` later.
///
/// `client_focused` overrides all of the above: a pane the attached
/// client currently has open (`ilium_ipc::ClientRequest::SetPaneFocus`)
/// always polls at `FOCUSED_POLL_INTERVAL`, the loop's own fastest tier
/// cadence -- the pane the user is actually looking at right now should
/// never lag behind the coarser working/idle tiers, regardless of what
/// its last classification was.
///
/// Whether a pane that was started *with a command* is still waiting for that
/// command to become the agent it will be recognised as.
///
/// The first check of a new pane runs the instant it is spawned, when the
/// process tree can still be the shell that is about to `exec` the command
/// (the exec itself is slow where the OS vets a freshly written executable,
/// and a `node` shim takes longer still). That check classifies the pane as a
/// plain shell, which polls on the idle tier -- 45 s by default -- so the agent
/// would sit unrecognised for most of a minute, and nothing shortens that wait:
/// the output it then prints only brings the next check forward for a pane
/// already known to hold an agent. Until an agent is seen (or the window
/// lapses), such a pane is rechecked at the focused cadence instead.
///
/// Only command panes: a plain shell's agent is started by the user typing it,
/// and that Enter already forces a recheck.
fn is_awaiting_launched_agent(
    origin: &crate::pane::TerminalOrigin,
    status: &PaneStatus,
    launched_at: Instant,
    now: Instant,
) -> bool {
    matches!(
        origin,
        crate::pane::TerminalOrigin::Command(_)
            | crate::pane::TerminalOrigin::CustomAgent { frozen: false, .. }
    ) && matches!(status, PaneStatus::PlainShell)
        && now.saturating_duration_since(launched_at) < LAUNCH_FAST_POLL_WINDOW
}

fn unavailable_observation_retry(now: Instant) -> Instant {
    now + FOCUSED_POLL_INTERVAL
}

fn observation_unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// Allow three scheduled checks, with a floor for a briefly busy server.
fn detection_stale_after_millis(interval: Duration) -> u64 {
    interval
        .saturating_mul(3)
        .max(Duration::from_secs(30))
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// Takes `&DetectionConfig` rather than `&ServerState` -- this is a pure
/// decision over the classified status, the focus flag, and the two
/// configured durations, with no need for anything else `ServerState`
/// carries; a narrower parameter keeps it unit-testable without
/// constructing a whole server.
fn interval_for(
    status: &PaneStatus,
    client_focused: bool,
    detection_config: &crate::config::DetectionConfig,
) -> Duration {
    if client_focused {
        return FOCUSED_POLL_INTERVAL;
    }
    if is_active_agent_turn(status) {
        detection_config.working_poll_interval
    } else if status.agent_state().is_some() {
        detection_config
            .idle_poll_interval
            .min(AGENT_IDLE_POLL_CEILING)
    } else {
        detection_config.idle_poll_interval
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DetectionConfig;
    use ilium_core::{AgentActivity, AgentClass};

    #[test]
    fn cached_session_birth_change_requires_rediscovery() {
        assert!(!cached_session_owner_changed(None, None, None));
        assert!(!cached_session_owner_changed(None, Some(10), None));
        assert!(!cached_session_owner_changed(
            Some(10),
            Some(10),
            Some(true)
        ));
        assert!(cached_session_owner_changed(Some(10), Some(11), Some(true)));
        assert!(cached_session_owner_changed(Some(10), None, Some(true)));
        assert!(cached_session_owner_changed(
            Some(10),
            Some(10),
            Some(false)
        ));
        assert!(cached_session_owner_changed(Some(10), Some(10), None));
    }

    #[tokio::test]
    async fn shell_ownership_observation_uses_the_admitted_io_worker() {
        let execution = crate::execution::ServerExecution::start().expect("execution bank");
        let result = execution
            .detection
            .run(
                Lane::Io,
                JobCost {
                    input_bytes: std::mem::size_of::<NodeId>(),
                    result_bytes: std::mem::size_of::<(NodeId, Option<bool>)>(),
                },
                |context: ilium_execution::JobContext| {
                    collect_shell_ownership(
                        vec![NodeId(1)],
                        vec![(NodeId(1), ())],
                        |_: ()| {
                            Some(
                                std::thread::current()
                                    .name()
                                    .is_some_and(|name| name.starts_with("ilium-exec-io-")),
                            )
                        },
                        || context.stop_requested(),
                    )
                },
            )
            .await
            .expect("shell observation job");
        assert_eq!(result.view().as_slice(), &[(NodeId(1), Some(true))]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_session_claim_during_evidence_invalidates_the_old_claim() {
        use crate::state::ServerStateOptions;
        let directory = tempfile::tempdir().expect("directory");
        let (sound_requests, _) = crate::sounds::test_channel(1);
        let state = Arc::new(ServerState::new(ServerStateOptions {
            session_name: "claim-race-fixture".into(),
            session_cwd: directory.path().into(),
            home_dir: directory.path().into(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("test.sock"),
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
            .set(crate::execution::ServerExecution::start().expect("bank"))
            .is_ok());
        let group_id = state
            .tree
            .write()
            .await
            .add_group(ilium_core::ROOT_ID, "claim race")
            .expect("group");
        let due_pane = state
            .tree
            .write()
            .await
            .add_pane(group_id, "due", ilium_core::PaneContentKind::Terminal)
            .expect("due pane");
        let other_pane = state
            .tree
            .write()
            .await
            .add_pane(group_id, "other", ilium_core::PaneContentKind::Terminal)
            .expect("other pane");
        let session_id = "11111111-1111-4111-8111-111111111111";
        let spawn = || {
            crate::pane::TerminalPaneRuntime::new(
                ilium_pty::PtySession::spawn(
                    ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                        .arg("-c")
                        .arg("exec cat"),
                )
                .expect("isolated fixture PTY"),
                crate::pane::TerminalOrigin::PlainShell,
                None,
                Duration::from_secs(1),
            )
        };
        let mut due_runtime = spawn();
        due_runtime.session_id = Some(session_id.to_owned());
        due_runtime.session_agent_class = Some(AgentClass::Codex);
        let mut other_runtime = spawn();
        other_runtime.detection_schedule.next_due = Instant::now() + Duration::from_secs(60);
        state.panes.write().await.extend([
            (due_pane, PaneResource::Terminal(Box::new(due_runtime))),
            (other_pane, PaneResource::Terminal(Box::new(other_runtime))),
        ]);

        let owner = state.execution.get().expect("owner");
        let retention = owner
            .detection
            .foundation
            .try_reserve(
                Lane::Io,
                JobCost {
                    input_bytes: PROCESS_TABLE_BYTES,
                    result_bytes: 0,
                },
            )
            .expect("cache admission");
        let process_table = Arc::new(CachedProcessTable::new(retention));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            run_due_panes_with_hook(
                &task_state,
                &process_table,
                &ProcessTableFreshness::uniform(0),
                move || {
                    let _ = started_tx.send(());
                    release_rx.recv().expect("release evidence fixture");
                },
            )
            .await
        });
        started_rx.await.expect("evidence started");

        // Introduce a duplicate claim only after phase 1 captured the unique
        // owner and while phase 2 is held outside the registry locks.
        if let Some(PaneResource::Terminal(runtime)) =
            state.panes.write().await.get_mut(&other_pane)
        {
            runtime.session_id = Some(session_id.to_owned());
            runtime.session_agent_class = Some(AgentClass::Codex);
        } else {
            panic!("non-due terminal fixture disappeared");
        }
        release_tx.send(()).expect("release evidence");
        task.await
            .expect("coordinator")
            .expect("detection reconciliation");

        let panes = state.panes.read().await;
        let Some(PaneResource::Terminal(runtime)) = panes.get(&due_pane) else {
            panic!("due terminal fixture disappeared");
        };
        assert_eq!(runtime.session_id, None);
        drop(panes);
        for pane_id in [due_pane, other_pane] {
            if let Some(PaneResource::Terminal(mut runtime)) =
                state.panes.write().await.remove(&pane_id)
            {
                runtime.session.kill().expect("clean fixture PTY");
            }
        }
        owner.request_shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocked_evidence_cannot_reclassify_a_replaced_pty() {
        use crate::state::ServerStateOptions;
        let directory = tempfile::tempdir().expect("directory");
        let (sound_requests, _) = crate::sounds::test_channel(1);
        let state = Arc::new(ServerState::new(ServerStateOptions {
            session_name: "evidence-replacement".into(),
            session_cwd: directory.path().into(),
            home_dir: directory.path().into(),
            snapshot_path: directory.path().join("test.json"),
            socket_path: directory.path().join("test.sock"),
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
            .set(crate::execution::ServerExecution::start().expect("bank"))
            .is_ok());
        let group_id = state
            .tree
            .write()
            .await
            .add_group(ilium_core::ROOT_ID, "fixture group")
            .expect("group");
        let pane_id = state
            .tree
            .write()
            .await
            .add_pane(group_id, "fixture", ilium_core::PaneContentKind::Terminal)
            .expect("pane");
        let marker = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        state
            .tree
            .write()
            .await
            .set_pane_status(pane_id, marker.clone())
            .expect("status");
        let spawn = || {
            crate::pane::TerminalPaneRuntime::new(
                ilium_pty::PtySession::spawn(
                    ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                        .arg("-c")
                        .arg("exec cat"),
                )
                .expect("isolated fixture PTY"),
                crate::pane::TerminalOrigin::PlainShell,
                None,
                Duration::from_secs(1),
            )
        };
        state
            .panes
            .write()
            .await
            .insert(pane_id, PaneResource::Terminal(Box::new(spawn())));
        let owner = state.execution.get().expect("owner");
        let retention = owner
            .detection
            .foundation
            .try_reserve(
                Lane::Io,
                JobCost {
                    input_bytes: PROCESS_TABLE_BYTES,
                    result_bytes: 0,
                },
            )
            .expect("cache admission");
        let process_table = Arc::new(CachedProcessTable::new(retention));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            run_due_panes_with_hook(
                &task_state,
                &process_table,
                &ProcessTableFreshness::uniform(0),
                move || {
                    let _ = started_tx
                        .send(std::thread::current().name().unwrap_or_default().to_owned());
                    release_rx.recv().expect("release evidence fixture");
                },
            )
            .await
        });
        let evidence_thread = started_rx.await.expect("native job started");
        // Actual mutation stays responsive while evidence is blocked. The new
        // PTY deliberately keeps generation zero, isolating instance fencing.
        let previous = tokio::time::timeout(Duration::from_secs(2), state.panes.write())
            .await
            .expect("registry remains responsive")
            .insert(pane_id, PaneResource::Terminal(Box::new(spawn())))
            .expect("old runtime");
        release_tx.send(()).expect("release");
        task.await
            .expect("coordinator")
            .expect("evidence applied or fenced");
        assert!(
            evidence_thread.starts_with("ilium-exec-cpu-"),
            "process and screen classification ran on {evidence_thread:?}, not the CPU bank"
        );
        assert!(
            matches!(&state.tree.read().await.get(pane_id).expect("pane").kind, ilium_core::NodeKind::Pane { status, .. } if status == &marker)
        );
        if let PaneResource::Terminal(mut runtime) = previous {
            runtime.session.kill().expect("clean old fixture");
        }
        if let Some(PaneResource::Terminal(mut runtime)) =
            state.panes.write().await.remove(&pane_id)
        {
            runtime.session.kill().expect("clean replacement fixture");
        }
        owner.request_shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_cached_agent_identity_revokes_queued_input_epoch() {
        let directory = tempfile::tempdir().expect("isolated directory");
        let (sound_requests, _) = crate::sounds::test_channel(1);
        let state = Arc::new(ServerState::new(crate::state::ServerStateOptions {
            session_name: "stale-identity-fixture".into(),
            session_cwd: directory.path().into(),
            home_dir: directory.path().into(),
            snapshot_path: directory.path().join("snapshot.json"),
            socket_path: directory.path().join("test.sock"),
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
            .set(crate::execution::ServerExecution::start().expect("bank"))
            .is_ok());
        let group = state
            .tree
            .write()
            .await
            .add_group(ilium_core::ROOT_ID, "fixture group")
            .expect("group");
        let pane_id = state
            .tree
            .write()
            .await
            .add_pane(group, "fixture", ilium_core::PaneContentKind::Terminal)
            .expect("pane");
        state
            .tree
            .write()
            .await
            .set_pane_status(
                pane_id,
                PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None),
            )
            .expect("agent status");
        let session = ilium_pty::PtySession::spawn(
            ilium_pty::PtyCommand::new("/bin/sh", directory.path(), 24, 80)
                .arg("-c")
                .arg("exec cat"),
        )
        .expect("fixture PTY");
        let mut runtime = crate::pane::TerminalPaneRuntime::new(
            session,
            crate::pane::TerminalOrigin::PlainShell,
            None,
            Duration::from_secs(1),
        );
        let stale_identity = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: u32::MAX - 1,
            started_at_unix_seconds: 1,
            process_name: "codex".into(),
            matched_signature: "codex".into(),
            process_tree_depth: 1,
        };
        runtime.agent_process_key = Some(crate::pane::agent_process_key(&stale_identity));
        runtime.detection_schedule.cached_identity = Some(stale_identity);
        runtime.detection_schedule.identity_system_generation = Some(1);
        runtime.detection_schedule.next_due = Instant::now() - Duration::from_millis(1);
        runtime.agent_input_available = true;
        let mut cancellation = runtime.agent_input_cancel.subscribe();
        state
            .panes
            .write()
            .await
            .insert(pane_id, PaneResource::Terminal(Box::new(runtime)));
        let owner = state.execution.get().expect("owner");
        let retention = owner
            .detection
            .foundation
            .try_reserve(
                Lane::Io,
                JobCost {
                    input_bytes: PROCESS_TABLE_BYTES,
                    result_bytes: 0,
                },
            )
            .expect("cache admission");
        let process_table = Arc::new(CachedProcessTable::new(retention));
        run_due_panes(&state, &process_table, &ProcessTableFreshness::uniform(1))
            .await
            .expect("stale evidence reduction");
        tokio::time::timeout(Duration::from_secs(2), cancellation.changed())
            .await
            .expect("input cancellation emitted")
            .expect("input cancellation channel open");
        assert_eq!(*cancellation.borrow_and_update(), 1);
        let mut panes = state.panes.write().await;
        let Some(PaneResource::Terminal(mut runtime)) = panes.remove(&pane_id) else {
            panic!("fixture runtime remains");
        };
        assert!(!runtime.agent_input_available);
        drop(panes);
        runtime.session.kill().expect("close fixture");
        owner.request_shutdown();
    }

    fn config() -> DetectionConfig {
        DetectionConfig {
            working_poll_interval: Duration::from_secs(5),
            idle_poll_interval: Duration::from_secs(45),
            auto_answer_interstitial_prompts: true,
        }
    }

    #[test]
    fn nearest_detection_deadline_is_exact_and_overdue_is_immediate() {
        let now = Instant::now();
        assert_eq!(
            minimum_detection_delay(
                [
                    now + Duration::from_millis(875),
                    now + Duration::from_millis(23),
                    now + Duration::from_secs(4),
                ]
                .into_iter(),
                now,
            ),
            Some(Duration::from_millis(23))
        );
        assert_eq!(
            minimum_detection_delay([now - Duration::from_millis(1)].into_iter(), now),
            Some(Duration::ZERO)
        );
        assert_eq!(minimum_detection_delay(std::iter::empty(), now), None);
    }

    #[test]
    fn claude_session_record_rechecks_only_a_verified_different_session() {
        assert!(!claude_session_record_requires_rediscovery(
            Some("old"),
            None
        ));
        assert!(!claude_session_record_requires_rediscovery(
            Some("old"),
            Some("old")
        ));
        assert!(claude_session_record_requires_rediscovery(
            Some("old"),
            Some("new")
        ));
    }

    #[test]
    fn verified_same_process_session_skips_rediscovery_until_ambiguous() {
        let identity = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 42,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 1,
        };
        let mut ambiguous = std::collections::HashSet::new();
        assert!(session_owner_is_stable(
            Some("session-a"),
            Some(&AgentClass::Codex),
            Some(42),
            Some(1),
            false,
            &identity,
            &ambiguous,
        ));

        ambiguous.insert("session-a".to_string());
        assert!(!session_owner_is_stable(
            Some("session-a"),
            Some(&AgentClass::Codex),
            Some(42),
            Some(1),
            false,
            &identity,
            &ambiguous,
        ));
        ambiguous.clear();
        assert!(!session_owner_is_stable(
            Some("session-a"),
            Some(&AgentClass::Codex),
            Some(99),
            Some(1),
            false,
            &identity,
            &ambiguous,
        ));
        assert!(!session_owner_is_stable(
            Some("session-a"),
            Some(&AgentClass::Codex),
            Some(42),
            Some(1),
            true,
            &identity,
            &ambiguous,
        ));
        assert!(!session_owner_is_stable(
            Some("session-a"),
            Some(&AgentClass::Codex),
            Some(42),
            Some(2),
            false,
            &identity,
            &ambiguous,
        ));
    }

    #[test]
    fn confirmed_goal_survives_inconclusive_frames_only_for_the_same_agent_process() {
        let codex = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 42,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 1,
        };
        let active = classify_identity(
            Some(&codex),
            "› Send a message\n\nmodel · workspace · Working · Pursuing goal (16m)",
            None,
        );
        assert!(matches!(
            active.status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: AgentClass::Codex,
                goal: Some(ilium_core::GoalState::Active),
                ..
            })
        ));
        let owner = active
            .confirmed_goal_owner
            .expect("positive footer evidence must establish process ownership");
        assert_eq!(
            owner.evidence_line.as_deref(),
            Some("model · workspace · Working · Pursuing goal (16m)")
        );
        assert_eq!(
            owner.evidence_rule,
            Some(ilium_detect::GoalEvidenceRule::CodexFooterGoalSegment)
        );
        assert_eq!(owner.evidence_pattern, Some("pursuing goal ("));

        let transient = classify_identity(Some(&codex), "Working (esc to interrupt)", Some(&owner));
        assert!(matches!(
            transient.status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: AgentClass::Codex,
                goal: Some(ilium_core::GoalState::Active),
                ..
            })
        ));
        assert_eq!(transient.confirmed_goal_owner.as_ref(), Some(&owner));

        let completed = classify_identity(
            Some(&codex),
            "› Send a message\n\nmodel · workspace · Ready · Goal achieved (20m)",
            Some(&owner),
        );
        assert!(matches!(
            completed.status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: AgentClass::Codex,
                goal: Some(ilium_core::GoalState::Reached),
                ..
            })
        ));
        assert_eq!(
            completed
                .confirmed_goal_owner
                .as_ref()
                .map(|owner| owner.goal_state),
            Some(ilium_core::GoalState::Reached)
        );

        let replacement = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 43,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 1,
        };
        let replacement_without_evidence =
            classify_identity(Some(&replacement), "Send a message", Some(&owner));
        assert!(matches!(
            replacement_without_evidence.status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: AgentClass::Codex,
                ..
            })
        ));
        assert_eq!(replacement_without_evidence.confirmed_goal_owner, None);

        let reused_pid = ilium_detect::AgentIdentity {
            pid: codex.pid,
            started_at_unix_seconds: codex.started_at_unix_seconds + 1,
            ..codex.clone()
        };
        let reused_pid_without_evidence =
            classify_identity(Some(&reused_pid), "Send a message", Some(&owner));
        assert!(matches!(
            reused_pid_without_evidence.status,
            PaneStatus::Agent(ilium_core::AgentState {
                class: AgentClass::Codex,
                ..
            })
        ));
        assert_eq!(reused_pid_without_evidence.confirmed_goal_owner, None);
        assert!(explain_goal_decision(
            &reused_pid_without_evidence.status,
            reused_pid_without_evidence.goal_evidence,
            reused_pid_without_evidence.goal_was_retained,
        )
        .starts_with("Unknown —"));
    }

    #[test]
    fn volatile_terminal_counters_do_not_create_distinct_detection_evidence() {
        let first =
            normalize_dynamic_terminal_evidence("Moonwalking… 1/2 · 6s · 42 tokens · process 314");
        let second =
            normalize_dynamic_terminal_evidence("Moonwalking… 2/2 · 7s · 99 tokens · process 2718");

        assert_eq!(first, second);
        assert_eq!(
            first,
            "Moonwalking… <number>/<number> · <number>s · <number> tokens · process <number>"
        );
    }

    #[test]
    fn debug_explanations_state_why_goal_and_activity_decisions_were_applied() {
        let status = PaneStatus::from_activity(
            AgentClass::Codex,
            AgentActivity::Done,
            Some(ilium_core::GoalState::Active),
        );

        assert!(
            explain_goal_decision(&status, Some(ilium_detect::GoalEvidence::Unknown), true,)
                .contains("exact same agent process")
        );
        let idle_explanation = explain_activity_decision(
            &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None),
            &status,
            Some(ilium_detect::ActivityEvidence::NoActiveMarker),
            false,
        );
        assert!(idle_explanation.contains("Consecutive Idle samples"));
        for rejected_rule in [
            "interrupt hint",
            "provider live-status line",
            "background-wait line",
            "post-turn running suffix",
            "yes/no confirmation",
            "Claude folder-trust choice",
            "interactive selection menu",
        ] {
            assert!(
                idle_explanation.contains(rejected_rule),
                "idle explanation must name the checked {rejected_rule} rule"
            );
        }
    }

    #[test]
    fn debug_status_names_the_same_projection_rules_as_the_sidebar() {
        let status = PaneStatus::from_activity(
            AgentClass::Codex,
            AgentActivity::Working,
            Some(ilium_core::GoalState::Blocked),
        );
        let description = describe_pane_status(&status, &[], true);
        assert!(description.contains("Projected objective B3: Goal(Blocked)"));
        assert!(description.contains("projected now A2: Working"));
    }

    #[test]
    fn verified_session_explanation_is_stable_after_the_resolution_tick() {
        let identity = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 42,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 1,
        };

        assert_eq!(
            explain_session_decision(Some(&identity), Some("session-a")),
            "Verified session \"session-a\" belongs to the same Codex process 42 and canonical project."
        );
    }

    /// Regression test: `WaitingApproval` must poll on the fast tier, same
    /// as `Working` -- previously it shared the slow `idle_poll_interval`
    /// tier with genuinely-static states, so a pane that was ever
    /// misclassified as `WaitingApproval` on one transient screen (or had
    /// its prompt genuinely answered) could show a stale badge for up to
    /// `idle_poll_interval` after the real screen content had already moved
    /// on.
    #[test]
    fn waiting_approval_polls_on_the_fast_tier_like_working() {
        let config = config();
        let waiting =
            PaneStatus::from_activity(AgentClass::Claude, AgentActivity::WaitingApproval, None);
        let working = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None);
        assert_eq!(
            interval_for(&waiting, false, &config),
            config.working_poll_interval
        );
        assert_eq!(
            interval_for(&working, false, &config),
            config.working_poll_interval
        );
    }

    #[test]
    fn waiting_background_polls_on_the_fast_tier_like_working() {
        let config = config();
        let waiting_background =
            PaneStatus::from_activity(AgentClass::Claude, AgentActivity::WaitingBackground, None);
        assert_eq!(
            interval_for(&waiting_background, false, &config),
            config.working_poll_interval
        );
    }

    #[test]
    fn background_task_still_running_polls_on_the_fast_tier_like_working() {
        let config = config();
        let background_task_still_running = PaneStatus::from_activity(
            AgentClass::Claude,
            AgentActivity::BackgroundTaskStillRunning,
            None,
        );
        assert_eq!(
            interval_for(&background_task_still_running, false, &config),
            config.working_poll_interval
        );
    }

    #[test]
    fn idle_agents_poll_faster_than_plain_shells() {
        let config = config();
        let idle = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None);
        let done = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Done, None);
        let agent_interval = config.idle_poll_interval.min(AGENT_IDLE_POLL_CEILING);
        assert!(agent_interval < config.idle_poll_interval);
        assert_eq!(interval_for(&idle, false, &config), agent_interval);
        assert_eq!(interval_for(&done, false, &config), agent_interval);
        assert_eq!(
            interval_for(&PaneStatus::PlainShell, false, &config),
            config.idle_poll_interval
        );
    }

    /// A client-focused pane always polls at `FOCUSED_POLL_INTERVAL`,
    /// overriding even the slow tier -- the pane the user is actually
    /// looking at right now must never lag behind coarser tiers.
    #[test]
    fn focused_pane_polls_on_the_focused_tier_regardless_of_status() {
        let config = config();
        let idle = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None);
        assert_eq!(interval_for(&idle, true, &config), FOCUSED_POLL_INTERVAL);
        assert_eq!(
            interval_for(&PaneStatus::PlainShell, true, &config),
            FOCUSED_POLL_INTERVAL
        );
    }

    fn output_wake_schedule(wake_on_output: bool) -> crate::pane::DetectionSchedule {
        crate::pane::DetectionSchedule {
            next_due: Instant::now() + Duration::from_secs(45),
            launched_at: Instant::now(),
            current_interval: Duration::from_secs(45),
            client_focused: false,
            last_forced: None,
            request_generation: 7,
            wake_on_output,
            last_output_wake: None,
            identity_system_generation: None,
            cached_identity: None,
            cached_screen_classification: None,
        }
    }

    /// Output on an idle-tier agent pane pulls its check to one second out,
    /// repeated output inside the spacing window coalesces at that window's
    /// end, and no wake ever invalidates an in-flight pass.
    #[test]
    fn output_wake_is_delayed_spaced_and_keeps_generation() {
        let mut schedule = output_wake_schedule(true);
        let t0 = Instant::now();
        assert!(wake_for_output(&mut schedule, t0));
        assert_eq!(schedule.next_due, t0 + OUTPUT_WAKE_DELAY);

        // The check ran and rescheduled far out; chatter inside the window
        // may only move it to the window boundary.
        schedule.next_due = t0 + Duration::from_secs(45);
        assert!(wake_for_output(&mut schedule, t0 + Duration::from_secs(2)));
        assert_eq!(schedule.next_due, t0 + OUTPUT_WAKE_MIN_SPACING);

        // After the window a new wake takes effect again.
        schedule.next_due = t0 + Duration::from_secs(45);
        let t1 = t0 + OUTPUT_WAKE_MIN_SPACING;
        assert!(wake_for_output(&mut schedule, t1));
        assert_eq!(schedule.next_due, t1 + OUTPUT_WAKE_DELAY);

        // An earlier deadline is never pushed back.
        assert!(!wake_for_output(&mut schedule, t1 + Duration::from_secs(1)));
        assert_eq!(schedule.request_generation, 7);
    }

    #[test]
    fn output_wake_ignores_panes_outside_the_slow_agent_tier() {
        let mut schedule = output_wake_schedule(false);
        let deadline = schedule.next_due;
        assert!(!wake_for_output(&mut schedule, Instant::now()));
        assert_eq!(schedule.next_due, deadline);
        assert!(schedule.last_output_wake.is_none());
    }

    /// Only an agent between turns that nobody is looking at wakes on output.
    #[test]
    fn only_idle_unfocused_agents_wake_on_output() {
        let idle = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None);
        let working = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None);
        assert!(wakes_on_output(&idle, false));
        assert!(!wakes_on_output(&idle, true), "focused panes poll at 1s");
        assert!(
            !wakes_on_output(&working, false),
            "working tier already polls"
        );
        assert!(!wakes_on_output(&PaneStatus::PlainShell, false));
    }

    /// `force_check` pulls `next_due` to `now` on first call. A second call
    /// within `FORCE_CHECK_DEBOUNCE` coalesces at the existing window boundary
    /// while still advancing the generation that invalidates an in-flight pass.
    #[test]
    fn force_check_is_debounced() {
        let mut schedule = crate::pane::DetectionSchedule {
            next_due: Instant::now() + Duration::from_secs(999),
            launched_at: Instant::now(),
            current_interval: Duration::from_secs(45),
            client_focused: false,
            last_forced: None,
            request_generation: 0,
            wake_on_output: false,
            last_output_wake: None,
            identity_system_generation: None,
            cached_identity: None,
            cached_screen_classification: None,
        };
        let t0 = Instant::now();
        assert!(force_check(&mut schedule, t0));
        assert_eq!(schedule.next_due, t0);
        assert_eq!(schedule.request_generation, 1);

        let t1 = t0 + Duration::from_secs(1);
        schedule.next_due = t0 + Duration::from_secs(30);
        assert!(force_check(&mut schedule, t1));
        assert_eq!(
            schedule.next_due,
            t0 + FORCE_CHECK_DEBOUNCE,
            "a second force must be coalesced at the current debounce boundary"
        );
        assert_eq!(schedule.request_generation, 2);

        let t2 = t0 + FORCE_CHECK_DEBOUNCE;
        schedule.next_due = t0 + Duration::from_secs(30);
        assert!(force_check(&mut schedule, t2));
        assert_eq!(
            schedule.next_due, t2,
            "a force after the debounce window must take effect"
        );
        assert_eq!(schedule.request_generation, 3);

        let t3 = t2 + Duration::from_secs(1);
        assert!(!force_check(&mut schedule, t3));
        assert_eq!(schedule.next_due, t2);
        assert_eq!(
            schedule.request_generation, 4,
            "even an already-earlier deadline must invalidate an in-flight pass"
        );
    }

    fn agent(activity: AgentActivity) -> PaneStatus {
        PaneStatus::from_activity(AgentClass::Claude, activity, None)
    }

    /// A command pane whose first check found only the shell must be rechecked
    /// quickly, for a bounded time, and never once it holds an agent.
    #[test]
    fn a_launched_command_pane_without_an_agent_is_rechecked_quickly_for_a_while() {
        use crate::pane::TerminalOrigin;

        let launched_at = Instant::now();
        let command = TerminalOrigin::Command("codex".to_string());
        let within_window = launched_at + LAUNCH_FAST_POLL_WINDOW - Duration::from_millis(1);
        let after_window = launched_at + LAUNCH_FAST_POLL_WINDOW;

        assert!(is_awaiting_launched_agent(
            &command,
            &PaneStatus::PlainShell,
            launched_at,
            within_window
        ));
        assert!(
            !is_awaiting_launched_agent(
                &command,
                &PaneStatus::PlainShell,
                launched_at,
                after_window
            ),
            "the fast cadence is bounded, so a command that is not an agent stops costing scans"
        );
        assert!(
            !is_awaiting_launched_agent(
                &command,
                &agent(AgentActivity::Idle),
                launched_at,
                within_window
            ),
            "a recognised agent returns to its own tier"
        );
        assert!(
            !is_awaiting_launched_agent(
                &TerminalOrigin::PlainShell,
                &PaneStatus::PlainShell,
                launched_at,
                within_window
            ),
            "a plain shell's agent is started by typing, which already forces a recheck"
        );
    }

    #[test]
    fn finishing_active_turn_requires_two_idle_samples() {
        let mut pending = false;
        let first = settle_agent_status(
            agent(AgentActivity::Idle),
            Some(&agent(AgentActivity::Working)),
            true,
            false,
            &mut pending,
        );
        assert_eq!(first, agent(AgentActivity::Working));
        assert!(pending);
        let second = settle_agent_status(
            agent(AgentActivity::Idle),
            Some(&first),
            true,
            false,
            &mut pending,
        );
        assert_eq!(second, agent(AgentActivity::Done));
        assert!(!pending);
    }

    #[test]
    fn done_stays_done_through_repeated_idle_detection() {
        let mut pending = false;
        assert_eq!(
            settle_agent_status(
                agent(AgentActivity::Idle),
                Some(&agent(AgentActivity::Done)),
                true,
                false,
                &mut pending,
            ),
            agent(AgentActivity::Done)
        );
    }

    #[test]
    fn already_idle_stays_idle_rather_than_becoming_done() {
        let mut pending = false;
        assert_eq!(
            settle_agent_status(
                agent(AgentActivity::Idle),
                Some(&agent(AgentActivity::Idle)),
                true,
                false,
                &mut pending,
            ),
            agent(AgentActivity::Idle)
        );
    }

    #[test]
    fn no_prior_status_never_promotes_to_done() {
        let mut pending = false;
        assert_eq!(
            settle_agent_status(agent(AgentActivity::Idle), None, false, false, &mut pending),
            agent(AgentActivity::Idle)
        );
    }

    #[test]
    fn one_idle_flicker_does_not_mark_completion() {
        let mut pending = false;
        let held = settle_agent_status(
            agent(AgentActivity::Idle),
            Some(&agent(AgentActivity::Working)),
            true,
            false,
            &mut pending,
        );
        assert_eq!(held, agent(AgentActivity::Working));
        assert_eq!(
            settle_agent_status(
                agent(AgentActivity::Working),
                Some(&held),
                true,
                false,
                &mut pending,
            ),
            agent(AgentActivity::Working)
        );
        assert!(!pending);
    }

    #[test]
    fn non_idle_raw_activity_clears_completion() {
        for raw in [
            AgentActivity::Working,
            AgentActivity::WaitingApproval,
            AgentActivity::WaitingBackground,
        ] {
            let mut pending = true;
            assert_eq!(
                settle_agent_status(
                    agent(raw),
                    Some(&agent(AgentActivity::Done)),
                    true,
                    false,
                    &mut pending
                ),
                agent(raw)
            );
            assert!(!pending);
        }
    }

    #[test]
    fn parked_or_replaced_agent_does_not_inherit_completion() {
        let mut pending = true;
        assert_eq!(
            settle_agent_status(
                agent(AgentActivity::Idle),
                Some(&agent(AgentActivity::Working)),
                true,
                true,
                &mut pending,
            ),
            agent(AgentActivity::Idle)
        );
        assert!(!pending);
        assert_eq!(
            settle_agent_status(
                agent(AgentActivity::Idle),
                Some(&agent(AgentActivity::Working)),
                false,
                false,
                &mut pending,
            ),
            agent(AgentActivity::Idle)
        );
        assert!(!pending);
    }

    #[test]
    fn duplicate_session_claims_have_no_arbitrary_winner() {
        let shared_session_id = "11111111-1111-4111-8111-111111111111";
        let unique_session_id = "22222222-2222-4222-8222-222222222222";
        let (unique_claims, ambiguous_session_ids) = partition_session_claims([
            (shared_session_id.to_string(), NodeId(10)),
            (unique_session_id.to_string(), NodeId(20)),
            (shared_session_id.to_string(), NodeId(30)),
        ]);

        assert_eq!(unique_claims.get(unique_session_id), Some(&NodeId(20)));
        assert!(!unique_claims.contains_key(shared_session_id));
        assert_eq!(
            ambiguous_session_ids,
            std::collections::HashSet::from([shared_session_id.to_string()])
        );
    }

    #[test]
    fn every_ownership_break_clears_a_stale_session_identity() {
        assert!(session_identity_is_stale(true, false, false, false));
        assert!(session_identity_is_stale(false, true, false, false));
        assert!(session_identity_is_stale(false, false, true, false));
        assert!(session_identity_is_stale(false, false, false, true));
        assert!(!session_identity_is_stale(false, false, false, false));
    }

    #[test]
    fn settling_rereads_only_previously_young_live_processes() {
        let previous = std::collections::HashSet::from([10, 11, 12]);
        // 10: now old; 11: still young; 12: exited; 13: newly seen young;
        // 14: old and never young.
        let live = [(10, 90), (11, 99), (13, 100), (14, 1)];
        let plan = plan_settling(&previous, live.into_iter(), 100);
        assert_eq!(plan.reread, vec![10, 11]);
        assert_eq!(
            plan.next_unsettled,
            std::collections::HashSet::from([11, 13])
        );
        let later = plan_settling(&plan.next_unsettled, [(11, 99), (13, 100)].into_iter(), 110);
        assert_eq!(later.reread, vec![11, 13]);
        assert!(later.next_unsettled.is_empty());
    }

    fn refresh_facts(pane: u64) -> DuePaneRefreshFacts {
        DuePaneRefreshFacts {
            pane_id: NodeId(pane),
            has_identity_generation: true,
            user_request_pending: false,
            cached_process_id: Some(1000 + pane as u32),
            subtree_refreshed_at: None,
        }
    }

    #[test]
    fn refresh_plan_scopes_pane_local_needs_to_those_panes() {
        let now = Instant::now();
        let recent_full = Some(now - Duration::from_secs(10));
        let fresh = Some(now - Duration::from_secs(1));
        let no_exits = std::collections::HashSet::new();
        let stable: Vec<_> = (1..=3)
            .map(|pane| DuePaneRefreshFacts {
                subtree_refreshed_at: fresh,
                ..refresh_facts(pane)
            })
            .collect();
        assert_eq!(
            plan_system_refresh(&stable, &no_exits, false, recent_full, now),
            SystemRefreshPlan::Reuse
        );

        // Each pane-local reason refreshes only its own pane.
        let mut mixed = stable.clone();
        mixed[0].has_identity_generation = false;
        mixed[2].user_request_pending = true;
        assert_eq!(
            plan_system_refresh(&mixed, &no_exits, false, recent_full, now),
            SystemRefreshPlan::Scoped(vec![NodeId(1), NodeId(3)])
        );
        let exited: std::collections::HashSet<u32> = [1002].into_iter().collect();
        assert_eq!(
            plan_system_refresh(&stable, &exited, false, recent_full, now),
            SystemRefreshPlan::Scoped(vec![NodeId(2)])
        );
        let mut aged = stable.clone();
        aged[1].subtree_refreshed_at = Some(now - MAXIMUM_STABLE_SYSTEM_SNAPSHOT_AGE);
        assert_eq!(
            plan_system_refresh(&aged, &no_exits, false, recent_full, now),
            SystemRefreshPlan::Scoped(vec![NodeId(2)])
        );
        // Agent-debug capture keeps per-tick evidence for every due pane.
        assert_eq!(
            plan_system_refresh(&stable, &no_exits, true, recent_full, now),
            SystemRefreshPlan::Scoped(vec![NodeId(1), NodeId(2), NodeId(3)])
        );

        // The whole host is re-read only when some pane needs facts and the
        // last full refresh is missing or past its interval.
        assert_eq!(
            plan_system_refresh(&mixed, &no_exits, false, None, now),
            SystemRefreshPlan::Full
        );
        assert_eq!(
            plan_system_refresh(
                &mixed,
                &no_exits,
                false,
                Some(now - FULL_HOST_REFRESH_INTERVAL),
                now
            ),
            SystemRefreshPlan::Full
        );
        assert_eq!(
            plan_system_refresh(&stable, &no_exits, false, None, now),
            SystemRefreshPlan::Reuse
        );
    }

    #[test]
    fn process_table_freshness_tracks_each_panes_generation() {
        let now = Instant::now();
        let mut freshness = ProcessTableFreshness::default();
        assert_eq!(freshness.subtree_refreshed_at(NodeId(1)), None);
        freshness.record_full(now);
        assert_eq!(freshness.pane_generation(NodeId(1)), 1);
        assert!(freshness.pane_is_current(NodeId(1)));

        let later = now + Duration::from_secs(2);
        freshness.record_scoped(&[NodeId(2)], later);
        // The scoped pane moved on; the other pane keeps its full-refresh
        // generation, so its cached identity stays valid but is not current.
        assert_eq!(freshness.pane_generation(NodeId(2)), 2);
        assert!(freshness.pane_is_current(NodeId(2)));
        assert_eq!(freshness.pane_generation(NodeId(1)), 1);
        assert!(!freshness.pane_is_current(NodeId(1)));
        assert_eq!(freshness.subtree_refreshed_at(NodeId(1)), Some(now));
        assert_eq!(freshness.subtree_refreshed_at(NodeId(2)), Some(later));

        freshness.retain_panes(|pane_id| pane_id != NodeId(2));
        assert_eq!(freshness.pane_generation(NodeId(2)), 1);
        freshness.record_full(later);
        assert!(freshness.pane_is_current(NodeId(1)));
        assert_eq!(freshness.pane_generation(NodeId(1)), 3);
    }

    /// Real processes: a scoped refresh rooted at this test process finds a
    /// newly spawned child without a whole-host scan, and drops it again once
    /// it has exited.
    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_refresh_finds_new_children_and_drops_exited_ones() {
        let own = Pid::from_u32(std::process::id());
        let mut system = System::new();
        let mut host_processes = crate::host_process_index::HostProcessIndex::default();
        assert!(refresh_process_table(
            &mut system,
            &mut host_processes,
            &[own],
            None
        ));
        assert!(host_processes.len() > 1);
        // Only the pane tree is read into the table, never the whole host.
        assert!(system.process(own).is_some());
        assert!(system.processes().len() < host_processes.len());

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let child_pid = Pid::from_u32(child.id());
        assert!(system.process(child_pid).is_none());
        assert!(!refresh_process_table(
            &mut system,
            &mut host_processes,
            &[own],
            Some(&[own])
        ));
        assert_eq!(
            system
                .process(child_pid)
                .and_then(|process| process.parent()),
            Some(own)
        );
        let index = ilium_detect::ProcessChildrenIndex::build(&system);
        assert!(ilium_detect::process_subtree(&index, &[own]).contains(&child_pid));

        child.kill().expect("kill sleep");
        child.wait().expect("reap sleep");
        assert!(!refresh_process_table(
            &mut system,
            &mut host_processes,
            &[own],
            Some(&[own])
        ));
        assert!(system.process(child_pid).is_none());
    }

    /// Real processes: a new process no pane reaches costs only its parent
    /// read and stays out of the table, and is read as soon as a pane root
    /// reaches it (a pane registered after its shell was first listed).
    #[cfg(target_os = "linux")]
    #[test]
    fn processes_outside_every_pane_stay_out_of_the_table_until_a_pane_reaches_them() {
        let own = Pid::from_u32(std::process::id());
        let mut system = System::new();
        let mut host_processes = crate::host_process_index::HostProcessIndex::default();
        refresh_process_table(&mut system, &mut host_processes, &[], None);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let child_pid = Pid::from_u32(child.id());
        refresh_process_table(&mut system, &mut host_processes, &[], Some(&[]));
        assert!(system.process(child_pid).is_none());
        assert!(host_processes
            .pane_tree_processes(&[own.as_u32()])
            .contains(&child_pid.as_u32()));

        refresh_process_table(&mut system, &mut host_processes, &[own], Some(&[]));
        assert_eq!(
            system
                .process(child_pid)
                .and_then(|process| process.parent()),
            Some(own)
        );
        child.kill().expect("kill sleep");
        child.wait().expect("reap sleep");
    }

    /// Outcome of one simulated minute of detection scheduling.
    #[derive(Debug, Default)]
    struct SimulatedMinute {
        full_refreshes: usize,
        scoped_refreshes: usize,
        scoped_pane_subtrees: usize,
        /// Estimated per-process `/proc` reads, using the live host's shape.
        proc_reads: usize,
        /// Forced or never-identified panes classified without fresh facts.
        stale_discoveries: usize,
    }

    /// Simulates the detection loop's refresh decisions for one minute with
    /// 150 panes at the default cadences: one focused pane (1 s), 20 working
    /// agents (10 s), 110 idle agents (15 s) and 19 plain shells (45 s). A
    /// user presses Enter in some pane every three seconds. With
    /// `discarded_pane`, one pane's classification is always discarded before
    /// write-back, so its user request stays pending (as a pass discarded by a
    /// concurrent session/title change leaves it). `legacy` replays the
    /// previous whole-host predicate; otherwise the scoped planner runs.
    fn simulate_detection_minute(legacy: bool, discarded_pane: Option<u64>) -> SimulatedMinute {
        // Measured live: 1,455 host processes, ~2.2 reads per process per
        // whole-host refresh; 519 processes below 151 pane roots (~3.4 each).
        const HOST_PROCESSES: usize = 1_455;
        const READS_PER_PROCESS: usize = 2;
        const PROCESSES_PER_PANE: usize = 4;
        const LISTING_READS: usize = 3;
        const NEW_OR_EXITED_PER_REFRESH: usize = 4;
        const STEP: Duration = Duration::from_millis(50);

        struct SimPane {
            interval: Duration,
            next_due: Instant,
            identity_generation_known: bool,
            request_pending: bool,
        }
        let start = Instant::now();
        let mut panes: Vec<SimPane> = (0..150_u64)
            .map(|index| SimPane {
                interval: match index {
                    0 => FOCUSED_POLL_INTERVAL,
                    1..=20 => Duration::from_secs(10),
                    21..=130 => AGENT_IDLE_POLL_CEILING,
                    _ => Duration::from_secs(45),
                },
                // Spread the first deadlines across a pane's interval.
                next_due: start + Duration::from_millis(index * 97 % 15_000),
                identity_generation_known: true,
                request_pending: false,
            })
            .collect();
        if let Some(pane) = discarded_pane {
            panes[pane as usize].request_pending = true;
        }
        let mut freshness = ProcessTableFreshness::default();
        freshness.record_full(start);
        let mut last_refresh_at = Some(start);
        let mut outcome = SimulatedMinute::default();
        let no_exits = std::collections::HashSet::new();
        let mut now = start;
        let mut next_enter = start;
        let mut enter_count = 0_u64;
        while now < start + Duration::from_secs(60) {
            if now >= next_enter {
                let pane = (enter_count * 37 % 150) as usize;
                panes[pane].request_pending = true;
                panes[pane].next_due = panes[pane].next_due.min(now);
                enter_count += 1;
                next_enter = now + Duration::from_secs(3);
            }
            let batch = select_due_pane_ids(
                panes
                    .iter()
                    .enumerate()
                    .map(|(index, pane)| (pane.next_due, NodeId(index as u64))),
                now,
                MAX_DUE_PANES,
            );
            if batch.is_empty() {
                now += STEP;
                continue;
            }
            let refreshed: Option<Vec<NodeId>> = if legacy {
                let any_pane_needs = panes.iter().any(|pane| {
                    pane.next_due <= now
                        && (!pane.identity_generation_known || pane.request_pending)
                });
                (system_snapshot_age_requires_refresh(last_refresh_at, now) || any_pane_needs).then(
                    || {
                        panes
                            .iter()
                            .enumerate()
                            .map(|(i, _)| NodeId(i as u64))
                            .collect()
                    },
                )
            } else {
                let facts: Vec<_> = batch
                    .iter()
                    .map(|pane_id| {
                        let pane = &panes[pane_id.0 as usize];
                        DuePaneRefreshFacts {
                            pane_id: *pane_id,
                            has_identity_generation: pane.identity_generation_known,
                            user_request_pending: pane.request_pending,
                            cached_process_id: Some(pane_id.0 as u32 + 1),
                            subtree_refreshed_at: freshness.subtree_refreshed_at(*pane_id),
                        }
                    })
                    .collect();
                match plan_system_refresh(
                    &facts,
                    &no_exits,
                    false,
                    freshness.last_full_refresh_at,
                    now,
                ) {
                    SystemRefreshPlan::Reuse => None,
                    SystemRefreshPlan::Full => Some(
                        panes
                            .iter()
                            .enumerate()
                            .map(|(i, _)| NodeId(i as u64))
                            .collect(),
                    ),
                    SystemRefreshPlan::Scoped(pane_ids) => Some(pane_ids),
                }
            };
            if let Some(pane_ids) = &refreshed {
                // Honour the refresh spacing exactly like the loop does.
                if let Some(last) = last_refresh_at {
                    now = now.max(last + MINIMUM_SYSTEM_REFRESH_SPACING);
                }
                if legacy || pane_ids.len() == panes.len() {
                    outcome.full_refreshes += 1;
                    outcome.proc_reads += HOST_PROCESSES * READS_PER_PROCESS;
                    freshness.record_full(now);
                } else {
                    outcome.scoped_refreshes += 1;
                    outcome.scoped_pane_subtrees += pane_ids.len();
                    outcome.proc_reads += LISTING_READS
                        + (pane_ids.len() * PROCESSES_PER_PANE + NEW_OR_EXITED_PER_REFRESH)
                            * READS_PER_PROCESS;
                    freshness.record_scoped(pane_ids, now);
                }
                last_refresh_at = Some(now);
            }
            for pane_id in batch {
                let fresh = refreshed
                    .as_ref()
                    .is_some_and(|pane_ids| pane_ids.contains(&pane_id));
                let pane = &mut panes[pane_id.0 as usize];
                if (pane.request_pending || !pane.identity_generation_known) && !fresh {
                    outcome.stale_discoveries += 1;
                }
                pane.next_due = now + pane.interval;
                if Some(pane_id.0) == discarded_pane {
                    pane.next_due = now + FOCUSED_POLL_INTERVAL;
                    continue;
                }
                pane.identity_generation_known = true;
                pane.request_pending = false;
            }
            now += STEP;
        }
        outcome
    }

    /// Reproduces the whole-host rescan cause with 150 panes and measures the
    /// scoped planner against it: the legacy predicate re-read the whole host
    /// at least every five seconds (some pane is always due) and on every
    /// tick while any due pane had a pending request; the planner re-reads
    /// only the panes that need it, still serving every request at once.
    #[test]
    fn scoped_refresh_cuts_proc_reads_for_150_panes() {
        for discarded_pane in [None, Some(42)] {
            let legacy = simulate_detection_minute(true, discarded_pane);
            let scoped = simulate_detection_minute(false, discarded_pane);
            println!(
                "PERF server.detection_refresh_minute panes=150 discarded_pane={discarded_pane:?} \
                 legacy_full={} legacy_proc_reads={} scoped_full={} scoped_refreshes={} \
                 scoped_pane_subtrees={} scoped_proc_reads={}",
                legacy.full_refreshes,
                legacy.proc_reads,
                scoped.full_refreshes,
                scoped.scoped_refreshes,
                scoped.scoped_pane_subtrees,
                scoped.proc_reads,
            );
            // The safety-net full refresh runs at most once per minute.
            assert!(scoped.full_refreshes <= 1, "{scoped:?}");
            assert!(legacy.full_refreshes >= 12, "{legacy:?}");
            assert!(
                scoped.proc_reads * 4 < legacy.proc_reads,
                "legacy {legacy:?} scoped {scoped:?}"
            );
            // No forced or new pane is ever classified without fresh facts.
            assert_eq!(scoped.stale_discoveries, 0, "{scoped:?}");
            assert_eq!(legacy.stale_discoveries, 0, "{legacy:?}");
        }
    }

    /// Real host cost of one whole-host refresh against one scoped refresh of
    /// 32 pane subtrees (one detection batch), counted from this process's
    /// own `/proc/self/io` read syscalls and bytes.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_full_versus_scoped_process_refresh() {
        fn io_counters() -> (u64, u64) {
            let text = std::fs::read_to_string("/proc/self/io").expect("read /proc/self/io");
            let field = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name))
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .expect("io field")
            };
            (field("syscr:"), field("rchar:"))
        }
        // A whole-host table only to choose realistic roots.
        let mut host_system = System::new();
        ilium_detect::refresh(&mut host_system);
        let host_processes = host_system.processes().len();
        // Roots: up to 32 processes heading a small subtree (two to ten
        // processes, like a pane shell running an agent) stand in for one
        // detection batch of pane shells.
        let index = ilium_detect::ProcessChildrenIndex::build(&host_system);
        let mut roots: Vec<Pid> = host_system
            .processes()
            .keys()
            .copied()
            .filter(|pid| (2..=10).contains(&ilium_detect::process_subtree(&index, &[*pid]).len()))
            .collect();
        roots.sort_unstable();
        roots.truncate(MAX_DUE_PANES);
        let subtree_processes = ilium_detect::process_subtree(&index, &roots).len();

        let mut system = System::new();
        let mut host_index = crate::host_process_index::HostProcessIndex::default();
        refresh_process_table(&mut system, &mut host_index, &roots, None);
        let (calls_before, bytes_before) = io_counters();
        refresh_process_table(&mut system, &mut host_index, &roots, None);
        let (calls_full, bytes_full) = io_counters();
        refresh_process_table(&mut system, &mut host_index, &roots, Some(&roots));
        let (calls_scoped, bytes_scoped) = io_counters();
        println!(
            "PERF server.process_refresh host_processes={host_processes} \
             subtree_processes={subtree_processes} full_read_syscalls={} full_read_bytes={} \
             scoped_read_syscalls={} scoped_read_bytes={}",
            calls_full - calls_before,
            bytes_full - bytes_before,
            calls_scoped - calls_full,
            bytes_scoped - bytes_full,
        );
    }

    #[test]
    fn stable_system_snapshots_are_reused_until_the_age_ceiling() {
        let now = Instant::now();
        assert!(system_snapshot_age_requires_refresh(None, now));
        assert!(!system_snapshot_age_requires_refresh(
            Some(now),
            now + MAXIMUM_STABLE_SYSTEM_SNAPSHOT_AGE - Duration::from_millis(1),
        ));
        assert!(system_snapshot_age_requires_refresh(
            Some(now),
            now + MAXIMUM_STABLE_SYSTEM_SNAPSHOT_AGE,
        ));
    }

    #[test]
    fn due_batches_take_the_oldest_deadlines_first() {
        let now = Instant::now();
        let schedules = (0..40_u64).map(|index| {
            // Low pane IDs carry the newest deadlines; one pane is not due.
            let age = Duration::from_millis(index * 10);
            let next_due = if index == 0 {
                now + Duration::from_secs(1)
            } else {
                now - age
            };
            (next_due, NodeId(100 - index))
        });
        let selected = select_due_pane_ids(schedules, now, MAX_DUE_PANES);
        assert_eq!(selected.len(), MAX_DUE_PANES);
        assert_eq!(selected[0], NodeId(100 - 39), "oldest deadline first");
        assert!(
            !selected.contains(&NodeId(100)),
            "a pane not yet due is skipped"
        );
        assert!(
            !selected.contains(&NodeId(100 - 1)),
            "the newest deadlines wait for the next batch, whatever their pane ID"
        );
    }

    #[test]
    fn unavailable_oldest_batch_yields_to_healthy_panes_without_freshness() {
        let now = Instant::now();
        let mut deadlines: Vec<_> = (0..MAX_DUE_PANES + 1)
            .map(|index| {
                (
                    now - Duration::from_secs((MAX_DUE_PANES + 1 - index) as u64),
                    NodeId(index as u64),
                )
            })
            .collect();
        let unavailable = select_due_pane_ids(deadlines.iter().copied(), now, MAX_DUE_PANES);
        assert_eq!(unavailable.len(), MAX_DUE_PANES);
        for (deadline, pane_id) in &mut deadlines {
            if unavailable.contains(pane_id) {
                *deadline = unavailable_observation_retry(now);
            }
        }
        assert_eq!(
            select_due_pane_ids(deadlines.into_iter(), now, MAX_DUE_PANES),
            vec![NodeId(MAX_DUE_PANES as u64)]
        );
    }

    #[test]
    fn freshness_threshold_tracks_poll_interval_with_busy_server_floor() {
        assert_eq!(detection_stale_after_millis(Duration::from_secs(1)), 30_000);
        assert_eq!(
            detection_stale_after_millis(Duration::from_secs(10)),
            30_000
        );
        assert_eq!(
            detection_stale_after_millis(Duration::from_secs(45)),
            135_000
        );
        assert_eq!(detection_stale_after_millis(Duration::MAX), u64::MAX);
    }

    #[test]
    fn failed_ticks_back_off_exponentially_up_to_a_ceiling() {
        assert_eq!(tick_failure_backoff(1), TICK_FAILURE_BACKOFF_INITIAL);
        assert_eq!(tick_failure_backoff(2), TICK_FAILURE_BACKOFF_INITIAL * 2);
        assert_eq!(tick_failure_backoff(3), TICK_FAILURE_BACKOFF_INITIAL * 4);
        assert_eq!(tick_failure_backoff(40), TICK_FAILURE_BACKOFF_MAXIMUM);
        assert_eq!(tick_failure_backoff(u32::MAX), TICK_FAILURE_BACKOFF_MAXIMUM);
    }

    #[test]
    fn discovery_and_evidence_reservations_fit_the_detection_result_budget() {
        // Evidence, discovery and staged transcript reads overlap; leave
        // sixteen MiB for staged results within the reserved detector bank.
        const {
            assert!(
                EVIDENCE_RESULT_BYTES + DISCOVERY_RESULT_BYTES
                    <= crate::execution::DETECTION_RESULT_BYTES - 16 * 1024 * 1024
            );
        }
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_system_refresh_coalescing() {
        const TICKS: usize = 10_000;
        let started_at = Instant::now();
        let mut last_refresh_at = None;
        let mut refreshes = 0;
        let benchmark_started_at = Instant::now();
        for tick in 0..TICKS {
            let now = started_at + Duration::from_millis(tick as u64);
            if system_snapshot_age_requires_refresh(last_refresh_at, now) {
                refreshes += 1;
                last_refresh_at = Some(now);
            }
        }
        println!(
            "PERF server.system_refresh_gate elapsed_ns={} baseline_refreshes={TICKS} coalesced_refreshes={refreshes}",
            benchmark_started_at.elapsed().as_nanos(),
        );
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_process_children_index_reuse() {
        const TICKS: usize = 100;
        let mut system = System::new();
        ilium_detect::refresh(&mut system);

        let rebuilt_started_at = Instant::now();
        for _tick in 0..TICKS {
            std::hint::black_box(ilium_detect::ProcessChildrenIndex::build(&system));
        }
        let rebuilt_elapsed = rebuilt_started_at.elapsed();

        let reused_index = ilium_detect::ProcessChildrenIndex::build(&system);
        let reused_started_at = Instant::now();
        for _tick in 0..TICKS {
            std::hint::black_box(&reused_index);
        }
        let reused_elapsed = reused_started_at.elapsed();
        println!(
            "PERF server.children_index rebuilt_ns={} reused_ns={}",
            rebuilt_elapsed.as_nanos() / TICKS as u128,
            reused_elapsed.as_nanos() / TICKS as u128,
        );
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_process_identity_cache_hit() {
        const PANES: usize = 49;
        const TICKS: usize = 10_000;
        let identity = Some(ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 42,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 2,
        });
        let started_at = Instant::now();
        for _tick in 0..TICKS {
            for _pane in 0..PANES {
                std::hint::black_box(cached_identity_for_generation(Some(7), 7, &identity));
            }
        }
        println!(
            "PERF server.identity_cache hit_ns={} process_tree_walks_per_cached_tick=0 baseline_walks_per_tick={PANES}",
            started_at.elapsed().as_nanos() / (TICKS * PANES) as u128,
        );
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_unchanged_screen_classification_cache() {
        const ITERATIONS: usize = 10_000;
        let identity = ilium_detect::AgentIdentity {
            class: AgentClass::Codex,
            pid: 42,
            started_at_unix_seconds: 1,
            process_name: "codex".to_string(),
            matched_signature: "codex".to_string(),
            process_tree_depth: 2,
        };
        let screen = format!(
            "{}\n› Continue implementation\nWorking (12m 30s) (esc to interrupt)",
            "representative transcript row with terminal content\n".repeat(60),
        );

        let baseline_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            std::hint::black_box(classify_identity(Some(&identity), &screen, None));
            std::hint::black_box(ilium_detect::is_fresh_agent_screen(
                &identity.class,
                &screen,
            ));
            std::hint::black_box(ilium_detect::interstitial_prompt_response(
                &identity.class,
                &screen,
            ));
        }
        let baseline_elapsed = baseline_started_at.elapsed();

        let classification = classify_identity(Some(&identity), &screen, None);
        let cache = ScreenClassificationCache {
            screen_generation: 7,
            request_generation: 0,
            identity: identity_key(Some(&identity)),
            input_goal_owner: None,
            classification,
            is_fresh_agent_screen: false,
            interstitial_prompt_response: None,
        };
        let cached_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            std::hint::black_box(reusable_screen_classification(
                Some(&cache),
                7,
                0,
                Some(&identity),
                None,
            ));
        }
        let cached_elapsed = cached_started_at.elapsed();
        println!(
            "PERF server.screen_classification baseline_ns={} cached_ns={}",
            baseline_elapsed.as_nanos() / ITERATIONS as u128,
            cached_elapsed.as_nanos() / ITERATIONS as u128,
        );
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_due_pane_collection_and_direct_snapshot_lookup() {
        const ITERATIONS: usize = 10_000;
        const PANES: usize = 49;
        let registry = (0_u64..PANES as u64)
            .map(|pane_id| (NodeId(pane_id), pane_id))
            .collect::<std::collections::HashMap<_, _>>();
        let due_ids = (0_u64..PANES as u64)
            .filter(|pane_id| pane_id % 5 == 0)
            .map(NodeId)
            .collect::<Vec<_>>();

        let baseline_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            let due_set = due_ids
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>();
            let selected = registry
                .iter()
                .filter(|(pane_id, _)| due_set.contains(pane_id))
                .map(|(pane_id, value)| (*pane_id, *value))
                .collect::<std::collections::HashMap<_, _>>();
            std::hint::black_box(selected);
        }
        let baseline_elapsed = baseline_started_at.elapsed();

        let direct_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            let mut selected = std::collections::HashMap::with_capacity(due_ids.len());
            for pane_id in &due_ids {
                if let Some(value) = registry.get(pane_id) {
                    selected.insert(*pane_id, *value);
                }
            }
            std::hint::black_box(selected);
        }
        let direct_elapsed = direct_started_at.elapsed();

        let unreserved_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            let mut due = Vec::new();
            for pane_id in 0_u64..PANES as u64 {
                due.push(NodeId(pane_id));
            }
            std::hint::black_box(due);
        }
        let unreserved_elapsed = unreserved_started_at.elapsed();

        let reserved_started_at = Instant::now();
        for _iteration in 0..ITERATIONS {
            let mut due = Vec::with_capacity(PANES);
            for pane_id in 0_u64..PANES as u64 {
                due.push(NodeId(pane_id));
            }
            std::hint::black_box(due);
        }
        let reserved_elapsed = reserved_started_at.elapsed();

        println!(
            "PERF server.screen_snapshot_selection baseline_ns={} direct_ns={} due_unreserved_ns={} due_reserved_ns={}",
            baseline_elapsed.as_nanos() / ITERATIONS as u128,
            direct_elapsed.as_nanos() / ITERATIONS as u128,
            unreserved_elapsed.as_nanos() / ITERATIONS as u128,
            reserved_elapsed.as_nanos() / ITERATIONS as u128,
        );
    }
}

#[cfg(test)]
mod ordered_auto_answer_tests {
    use super::*;
    #[test]
    fn retry_requires_zero_delivery_current_context_and_one_remaining_attempt() {
        let zero = Err(ilium_pty::DeliveryError {
            operation_id: Some(1),
            failure: ilium_pty::DeliveryFailure::Timeout,
        });
        assert_eq!(
            auto_answer_completion_phase(&zero, 1, true),
            AutoAnswerPhase::RetryableZero
        );
        assert_eq!(
            auto_answer_completion_phase(&zero, 2, true),
            AutoAnswerPhase::Suppressed
        );
        assert_eq!(
            auto_answer_completion_phase(&zero, 1, false),
            AutoAnswerPhase::Suppressed
        );
        for failure in [
            ilium_pty::DeliveryFailure::PartialWrite {
                requested: 2,
                written: 1,
                cause: ilium_platform::pty_io::WriteFailureKind::Timeout,
            },
            ilium_pty::DeliveryFailure::UnconfirmedWrite {
                requested: 2,
                definitely_written: 0,
                possibly_written: 2,
                cause: ilium_platform::pty_io::WriteFailureKind::Cancelled,
            },
        ] {
            let result = Err(ilium_pty::DeliveryError {
                operation_id: Some(1),
                failure,
            });
            assert_eq!(
                auto_answer_completion_phase(&result, 1, true),
                AutoAnswerPhase::Suppressed
            );
        }
        assert_eq!(
            auto_answer_completion_phase(&Ok(()), 1, false),
            AutoAnswerPhase::Delivered
        );
    }
}
