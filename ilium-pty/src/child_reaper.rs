//! Prepaid child custody established before native process creation, served
//! by ONE process-wide reaper thread for every PTY child instead of a thread
//! per pane.
//!
//! [`PendingChildReaper::start`] makes sure the shared reaper is running and
//! counts a pending handoff (the thread cannot retire while one exists) before
//! the caller enters portable-pty's process creation. A single handoff then
//! either attaches the child or abandons the spawn; cancellation cannot discard
//! an in-flight native spawn.
//!
//! The shared thread sleeps in one `poll(2)` over every child's pidfd plus a
//! wake eventfd (`ilium_platform::child_exit_watch`). Children without a pidfd
//! (non-Linux, old kernels, unknown process id) keep the old bounded polling,
//! driven by per-child deadlines on the same thread. The thread never blocks on
//! one pane: the child mutex is only ever `try_lock`ed (a busy mutex is retried
//! shortly), and a panicking child implementation is contained to its entry.
//! Each entry keeps the original child control and the session's admission
//! debit until its child is reaped, exactly like the former per-pane worker.

use super::{retain_child_exit, PtyChildExit};
use crate::admission::Custody;
use ilium_platform::child_exit_watch::{ChildExitWatch, ExitPoller, WakeSignal};
use ilium_platform::owned_worker::{
    spawn_owned, JoinDeadline, OwnedWorker, StopToken, WorkerExit, WorkerKind,
};
use portable_pty::Child;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::time::{Duration, Instant};

const CHILD_REAP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CHILD_REAP_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const CHILD_KILL_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// A held child mutex (birth-identity capture, a direct kill) is retried on
/// this backoff instead of blocking the shared thread for every other pane.
const CHILD_LOCK_RETRY_MIN: Duration = Duration::from_millis(2);
const CHILD_LOCK_RETRY_MAX: Duration = Duration::from_millis(50);
/// Custody ids share `ShutdownReport` with owned-worker ticket ids, which count
/// up from 1; the high bit keeps the two id spaces disjoint.
const CUSTODY_ID_BASE: u64 = 1 << 63;
type SharedChild = Arc<Mutex<Box<dyn Child + Send + Sync>>>;

static NEXT_CUSTODY_ID: AtomicU64 = AtomicU64::new(0);

/// Observable state of one child's custody, shared by its tickets and the
/// shared reaper entry.
struct CustodyState {
    id: u64,
    stop_requested: AtomicBool,
    exit: Mutex<Option<WorkerExit>>,
    changed: Condvar,
    #[cfg(test)]
    iterations: std::sync::atomic::AtomicUsize,
}

impl CustodyState {
    fn new() -> Arc<Self> {
        let sequence = NEXT_CUSTODY_ID.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            id: CUSTODY_ID_BASE | (sequence & !CUSTODY_ID_BASE),
            stop_requested: AtomicBool::new(false),
            exit: Mutex::new(None),
            changed: Condvar::new(),
            #[cfg(test)]
            iterations: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn publish(&self, exit: WorkerExit) {
        let mut slot = self.exit.lock().unwrap_or_else(|error| error.into_inner());
        if slot.is_none() {
            *slot = Some(exit);
        }
        self.changed.notify_all();
    }
}

/// Same surface as `WorkerTicket` for the session's child custody: cancel
/// requests termination, `join_until` observes the reap (or an abandoned
/// spawn), and the id is reported in `ShutdownReport`.
#[derive(Clone)]
pub(super) struct ReaperTicket {
    state: Arc<CustodyState>,
    hub: Arc<ReaperHub>,
}

impl ReaperTicket {
    pub(super) fn id(&self) -> u64 {
        self.state.id
    }

    /// Requests termination; the shared reaper kills the child (retrying once
    /// per second on failure) and keeps custody until it is reaped.
    pub(super) fn cancel(&self) {
        self.state.stop_requested.store(true, Ordering::Release);
        self.hub.wake.wake();
    }

    #[cfg(test)]
    pub(super) fn exit(&self) -> Option<WorkerExit> {
        *self
            .state
            .exit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Blocking wait, for a dedicated thread or Tokio `spawn_blocking` only.
    pub(super) fn join_until(&self, deadline: Instant) -> Result<WorkerExit, JoinDeadline> {
        let mut exit = self
            .state
            .exit
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(observed) = *exit {
                return Ok(observed);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(JoinDeadline {
                    worker_id: self.state.id,
                });
            }
            exit = self
                .state
                .changed
                .wait_timeout(exit, remaining)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }
}

/// The session's logical owner of its child custody. Dropping it requests
/// termination without blocking, like dropping an `OwnedWorker`.
pub(super) struct ChildCustody {
    ticket: ReaperTicket,
    /// The shared reaper holds a pidfd for this child, so it reaps and publishes
    /// the exit receipt as soon as the child exits: status readers can trust the
    /// receipt instead of issuing their own `wait4` polls.
    exit_watched: bool,
}

impl ChildCustody {
    pub(super) fn ticket(&self) -> ReaperTicket {
        self.ticket.clone()
    }

    pub(super) fn exit_watched(&self) -> bool {
        self.exit_watched
    }
}

impl Drop for ChildCustody {
    fn drop(&mut self) {
        self.ticket.cancel();
    }
}

/// Successful construction proves the shared reaper thread is running and
/// will stay running until this handoff resolves, before the caller enters
/// portable-pty's process creation callback.
pub(super) struct PendingChildReaper {
    ticket: ReaperTicket,
    receipt: Arc<Mutex<Option<PtyChildExit>>>,
    custody: Option<Custody>,
}

impl PendingChildReaper {
    pub(super) fn start(
        custody: Custody,
        receipt: Arc<Mutex<Option<PtyChildExit>>>,
    ) -> io::Result<Self> {
        let hub = ReaperHub::shared()?;
        hub.begin_handoff()?;
        Ok(Self {
            ticket: ReaperTicket {
                state: CustodyState::new(),
                hub,
            },
            receipt,
            custody: Some(custody),
        })
    }

    /// Cancellation before the handoff is honoured after attach: the reaper
    /// then terminates the child it receives.
    #[cfg(test)]
    pub(super) fn ticket(&self) -> ReaperTicket {
        self.ticket.clone()
    }

    #[cfg(test)]
    fn state(&self) -> Arc<CustodyState> {
        Arc::clone(&self.ticket.state)
    }

    /// Publish while the caller holds the child mutex through birth-identity
    /// capture. Custody exists immediately, but no wait/reap can recycle the
    /// process ID before that capture finishes (including during unwind): the
    /// shared reaper only `try_lock`s the child. The pidfd is opened here, while
    /// the child is certainly unreaped.
    pub(super) fn attach(mut self, control: SharedChild, process_id: Option<u32>) -> ChildCustody {
        let watch = process_id.and_then(|process_id| ChildExitWatch::open(process_id).ok());
        let custody = self.custody.take();
        let exit_watched = watch.is_some();
        let entry = Entry {
            state: Arc::clone(&self.ticket.state),
            control,
            process_id,
            receipt: Arc::clone(&self.receipt),
            _custody: custody,
            watch,
            needs_query: true,
            stop_seen: false,
            termination_requested: false,
            next_kill_attempt: Instant::now(),
            kill_failed: false,
            query_failed: false,
            poll_interval: CHILD_REAP_POLL_INTERVAL,
            lock_retry: CHILD_LOCK_RETRY_MIN,
            next_check: None,
        };
        self.ticket.hub.complete_handoff(Some(entry));
        ChildCustody {
            ticket: self.ticket.clone(),
            exit_watched,
        }
    }
}

impl Drop for PendingChildReaper {
    fn drop(&mut self) {
        // Attach takes the custody; a remaining one means the spawn was
        // abandoned (error or unwind before publication). Release the debit
        // BEFORE publishing the retirement, as a physical join would.
        if let Some(custody) = self.custody.take() {
            drop(custody);
            self.ticket.state.publish(WorkerExit::Joined);
            self.ticket.hub.complete_handoff(None);
        }
    }
}

/// One child in the shared reaper's custody.
struct Entry {
    state: Arc<CustodyState>,
    control: SharedChild,
    process_id: Option<u32>,
    receipt: Arc<Mutex<Option<PtyChildExit>>>,
    _custody: Option<Custody>,
    /// Linux pidfd: no timer while it is armed. Dropped after it reports exit.
    watch: Option<ChildExitWatch>,
    needs_query: bool,
    stop_seen: bool,
    termination_requested: bool,
    next_kill_attempt: Instant,
    kill_failed: bool,
    query_failed: bool,
    poll_interval: Duration,
    lock_retry: Duration,
    next_check: Option<Instant>,
}

enum Disposition {
    Keep,
    Reaped,
}

impl Entry {
    fn is_due(&mut self, now: Instant) -> bool {
        if !self.stop_seen && self.state.stop_requested.load(Ordering::Acquire) {
            self.stop_seen = true;
            return true;
        }
        match self.next_check {
            Some(deadline) => deadline <= now,
            None => self.needs_query,
        }
    }

    /// One status query (and termination attempt), never blocking on the
    /// child mutex. Ported unchanged from the former per-pane reaper loop.
    fn process(&mut self, now: Instant) -> Disposition {
        #[cfg(test)]
        self.state.iterations.fetch_add(1, Ordering::SeqCst);
        let process_id = self.process_id;
        let control = Arc::clone(&self.control);
        let mut child = match control.try_lock() {
            Ok(child) => child,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.next_check = Some(now + self.lock_retry);
                self.lock_retry = self.lock_retry.saturating_mul(2).min(CHILD_LOCK_RETRY_MAX);
                return Disposition::Keep;
            }
        };
        self.lock_retry = CHILD_LOCK_RETRY_MIN;
        self.needs_query = false;
        let stop = self.state.stop_requested.load(Ordering::Acquire);
        match child.try_wait() {
            Ok(Some(status)) => {
                retain_child_exit(&self.receipt, process_id, status);
                return Disposition::Reaped;
            }
            Err(error) => {
                if !self.query_failed {
                    self.query_failed = true;
                    tracing::warn!(?process_id, %error,
                        "PTY child status query failed; supervised reaper retains custody and retries");
                }
            }
            Ok(None) => {
                if self.query_failed {
                    self.query_failed = false;
                    tracing::info!(?process_id, "PTY child status query recovered");
                }
            }
        }
        // Not known to have exited (running, or the query failed): a stopped
        // custody still attempts termination, exactly like the former loop.
        if stop && !self.termination_requested && now >= self.next_kill_attempt {
            match child.kill() {
                Ok(()) => {
                    self.termination_requested = true;
                    if self.kill_failed {
                        tracing::info!(
                            ?process_id,
                            "PTY child termination request recovered; waiting for reap"
                        );
                    }
                }
                Err(error) => {
                    self.next_kill_attempt = Instant::now() + CHILD_KILL_RETRY_INTERVAL;
                    if !self.kill_failed {
                        self.kill_failed = true;
                        tracing::warn!(?process_id, %error,
                            "PTY child termination failed; supervised reaper retains custody and retries once per second");
                    }
                }
            }
        }
        drop(child);
        if self.watch.is_some() {
            // Deadlines only while a retry is pending; otherwise the pidfd
            // alone wakes this entry.
            let retry_pending =
                self.query_failed || (stop && !self.termination_requested && self.kill_failed);
            self.next_check = retry_pending.then_some(now + CHILD_KILL_RETRY_INTERVAL);
        } else {
            if stop {
                self.poll_interval = CHILD_REAP_POLL_INTERVAL;
            }
            self.next_check = Some(now + self.poll_interval);
            self.poll_interval = self
                .poll_interval
                .saturating_mul(2)
                .min(CHILD_REAP_IDLE_POLL_INTERVAL);
        }
        Disposition::Keep
    }

    /// Retire custody: release child control and the admission debit, THEN
    /// publish, so an observer of the join never sees a live debit.
    fn retire(self, exit: WorkerExit) {
        let state = Arc::clone(&self.state);
        drop(self);
        state.publish(exit);
    }
}

#[derive(Default)]
struct HubState {
    running: bool,
    /// Started handoffs that have not attached or abandoned yet.
    pending_handoffs: usize,
    incoming: Vec<Entry>,
    /// Logical owner of the current (or last) shared thread.
    _worker: Option<OwnedWorker>,
}

/// The process-wide reaper. Its thread runs only while it holds custody of at
/// least one child or a handoff is pending, then retires; the next spawn
/// starts a new one.
struct ReaperHub {
    wake: WakeSignal,
    state: Mutex<HubState>,
}

static REAPER_HUB: Mutex<Option<Arc<ReaperHub>>> = Mutex::new(None);

impl ReaperHub {
    fn shared() -> io::Result<Arc<Self>> {
        let mut installed = REAPER_HUB.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(hub) = installed.as_ref() {
            return Ok(Arc::clone(hub));
        }
        let wake = WakeSignal::new();
        if !wake.is_active() {
            // No eventfd: cancellation could not interrupt a pidfd sleep.
            return Err(io::Error::other("shared PTY reaper wake unavailable"));
        }
        let hub = Arc::new(Self {
            wake,
            state: Mutex::new(HubState::default()),
        });
        *installed = Some(Arc::clone(&hub));
        Ok(hub)
    }

    /// Counts a pending handoff and makes sure the thread runs. A thread
    /// creation failure is reported before any child process exists.
    fn begin_handoff(self: &Arc<Self>) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.running {
            let hub = Arc::clone(self);
            let wake_hub = Arc::clone(self);
            // The thread never stops on this token: it retires only once it
            // owns no custody. The old owner is replaced after that retirement.
            let worker = spawn_owned(
                "ilium-pty-reaper",
                WorkerKind::Cooperative,
                StopToken::default(),
                move || wake_hub.wake.wake(),
                move |_stop| hub.run(),
            )?;
            state.running = true;
            state._worker = Some(worker);
        }
        state.pending_handoffs += 1;
        Ok(())
    }

    fn complete_handoff(&self, entry: Option<Entry>) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.pending_handoffs = state.pending_handoffs.saturating_sub(1);
        if let Some(entry) = entry {
            state.incoming.push(entry);
        }
        drop(state);
        self.wake.wake();
    }

    fn run(&self) {
        // Declared first so it drops last, after `entries` retired custody.
        let _running = RunningGuard(self);
        let mut entries = Entries(Vec::new());
        let mut poller = ExitPoller::default();
        let mut exited = Vec::new();
        loop {
            {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                entries.0.append(&mut state.incoming);
                if entries.0.is_empty() && state.pending_handoffs == 0 {
                    state.running = false;
                    return;
                }
            }
            let now = Instant::now();
            let mut retired_any = false;
            let mut index = 0;
            while index < entries.0.len() {
                let entry = &mut entries.0[index];
                if !entry.is_due(now) {
                    index += 1;
                    continue;
                }
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| entry.process(now)));
                match outcome {
                    Ok(Disposition::Keep) => index += 1,
                    Ok(Disposition::Reaped) => {
                        retired_any = true;
                        entries.0.swap_remove(index).retire(WorkerExit::Joined)
                    }
                    Err(_) => {
                        retired_any = true;
                        tracing::error!(
                            process_id = ?entries.0[index].process_id,
                            "PTY child control panicked; its custody is retired as panicked"
                        );
                        entries.0.swap_remove(index).retire(WorkerExit::Panicked);
                    }
                }
            }
            if entries.0.is_empty() && retired_any {
                // Retire under the lock at the top of the loop (or pick up a
                // handoff that arrived meanwhile) instead of sleeping.
                continue;
            }
            let now = Instant::now();
            // An entry still needing its query without a retry deadline must
            // not sleep; every other entry sleeps until its own deadline or
            // its pidfd, and stop requests arrive through the wake signal.
            let timeout = entries
                .0
                .iter()
                .filter_map(|entry| match entry.next_check {
                    Some(deadline) => Some(deadline.saturating_duration_since(now)),
                    None => entry.needs_query.then_some(Duration::ZERO),
                })
                .min();
            exited.clear();
            poller.wait(
                &self.wake,
                entries
                    .0
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.watch.as_ref().map(|watch| (index, watch))),
                timeout,
                &mut exited,
            );
            for &index in &exited {
                if let Some(entry) = entries.0.get_mut(index) {
                    // A pidfd stays readable after exit: disarm it, then query.
                    // A child still reported running afterwards (should not
                    // happen) degrades to bounded polling instead of spinning.
                    entry.watch = None;
                    entry.needs_query = true;
                    entry.next_check = None;
                }
            }
        }
    }
}

/// Lets a later spawn restart the shared thread if this one unwound. A normal
/// retirement already cleared `running` under the lock; touching it again then
/// could clear the flag of a successor thread.
struct RunningGuard<'a>(&'a ReaperHub);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .running = false;
        }
    }
}

/// The shared thread's entries. If the thread itself ever unwinds, every
/// remaining custody is published as panicked instead of hanging joiners.
struct Entries(Vec<Entry>);

impl Drop for Entries {
    fn drop(&mut self) {
        for entry in self.0.drain(..) {
            entry.retire(WorkerExit::Panicked);
        }
    }
}

#[cfg(all(test, unix))]
#[path = "child_reaper_tests.rs"]
mod tests;
