//! One process-wide deadline worker for every PTY owner queue, replacing the
//! former per-pane `ilium-pty-queued-deadlines` thread.
//!
//! Queued commands have never reached the writer. This worker completes them
//! as proven zero delivery (timed out or cancelled) even while a pane's state
//! owner is held at an earlier reply, a parser lock or a native control call,
//! which is why it stays independent of every owner. It holds queues only
//! weakly: a closed or dropped queue leaves the table, so a closed pane keeps
//! no deadline work alive. Queue code tells it about the earliest deadline on
//! command admission and asks for an immediate scan on cancellation or close;
//! ordinary writer-completion wakes never reach it.
//!
//! Lock order: a queue may call into the hub while holding nothing or its own
//! state lock; the hub never holds its own lock while it calls into a queue.

use crate::owner_queue::{ExpiryScan, Queue};
use ilium_platform::owned_worker::{spawn_owned, OwnedWorker, StopToken, WorkerKind};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Instant;

struct HubEntry {
    queue: Weak<Queue>,
    /// Earliest known command deadline; `None` means no timer is needed.
    deadline: Option<Instant>,
    /// Scan as soon as possible (cancellation, close).
    dirty: bool,
}

#[derive(Default)]
struct HubState {
    entries: HashMap<u64, HubEntry>,
    next_id: u64,
    running: bool,
    /// Logical owner of the current (or last) shared thread.
    _worker: Option<OwnedWorker>,
}

pub(crate) struct ExpiryHub {
    state: Mutex<HubState>,
    changed: Condvar,
}

static EXPIRY_HUB: Mutex<Option<Arc<ExpiryHub>>> = Mutex::new(None);

impl ExpiryHub {
    fn shared() -> Arc<Self> {
        let mut installed = EXPIRY_HUB.lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(installed.get_or_insert_with(|| {
            Arc::new(Self {
                state: Mutex::new(HubState::default()),
                changed: Condvar::new(),
            })
        }))
    }

    /// Adds `queue` to the shared table, starting the thread if it retired.
    /// A thread creation failure is returned before the pane is admitted.
    pub(crate) fn register(queue: &Arc<Queue>) -> std::io::Result<ExpiryRegistration> {
        let hub = Self::shared();
        let mut state = hub.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.running {
            let thread_hub = Arc::clone(&hub);
            let wake_hub = Arc::clone(&hub);
            // The thread never stops on this token: it retires once the table
            // is empty. The old owner is replaced after that retirement.
            let worker = spawn_owned(
                "ilium-pty-deadlines",
                WorkerKind::Cooperative,
                StopToken::default(),
                move || wake_hub.changed.notify_all(),
                move |_stop| thread_hub.run(),
            )?;
            state.running = true;
            state._worker = Some(worker);
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.entries.insert(
            id,
            HubEntry {
                queue: Arc::downgrade(queue),
                deadline: None,
                dirty: true,
            },
        );
        drop(state);
        hub.changed.notify_all();
        Ok(ExpiryRegistration { hub, id })
    }

    /// Lowers the entry's timer to `deadline`; wakes the thread only when the
    /// earliest deadline actually moved earlier.
    pub(crate) fn schedule(&self, id: u64, deadline: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = state.entries.get_mut(&id) else {
            return;
        };
        if entry.deadline.is_some_and(|current| current <= deadline) {
            return;
        }
        entry.deadline = Some(deadline);
        drop(state);
        self.changed.notify_all();
    }

    /// Requests an immediate scan of one queue (cancellation, close).
    pub(crate) fn mark_dirty(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = state.entries.get_mut(&id) else {
            return;
        };
        entry.dirty = true;
        drop(state);
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn contains(&self, id: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .contains_key(&id)
    }

    fn remove(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.entries.remove(&id);
        drop(state);
        self.changed.notify_all();
    }

    fn run(&self) {
        let _running = RunningGuard(self);
        let mut due: Vec<(u64, Weak<Queue>)> = Vec::new();
        loop {
            {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                loop {
                    if state.entries.is_empty() {
                        state.running = false;
                        return;
                    }
                    let now = Instant::now();
                    let mut earliest: Option<Instant> = None;
                    for (id, entry) in state.entries.iter_mut() {
                        if entry.dirty || entry.deadline.is_some_and(|deadline| deadline <= now) {
                            // The scan recomputes the deadline; a concurrent
                            // admission can only lower it again meanwhile.
                            entry.dirty = false;
                            entry.deadline = None;
                            due.push((*id, Weak::clone(&entry.queue)));
                        } else if let Some(deadline) = entry.deadline {
                            earliest = Some(earliest.map_or(deadline, |e| e.min(deadline)));
                        }
                    }
                    if !due.is_empty() {
                        break;
                    }
                    state = match earliest {
                        Some(deadline) => {
                            self.changed
                                .wait_timeout(state, deadline.saturating_duration_since(now))
                                .unwrap_or_else(|error| error.into_inner())
                                .0
                        }
                        None => self
                            .changed
                            .wait(state)
                            .unwrap_or_else(|error| error.into_inner()),
                    };
                }
            }
            for (id, queue) in due.drain(..) {
                let Some(queue) = queue.upgrade() else {
                    self.remove(id);
                    continue;
                };
                match queue.expire_due() {
                    ExpiryScan::Closed => self.remove(id),
                    ExpiryScan::Next(Some(deadline)) => self.schedule(id, deadline),
                    ExpiryScan::Next(None) => {}
                }
            }
        }
    }
}

/// Lets a later registration restart the thread if this one unwound. A normal
/// retirement already cleared `running` under the lock.
struct RunningGuard<'a>(&'a ExpiryHub);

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

/// A queue's place in the shared deadline table; dropping it removes the
/// queue, so a closed pane leaves no deadline work behind.
pub(crate) struct ExpiryRegistration {
    hub: Arc<ExpiryHub>,
    id: u64,
}

impl ExpiryRegistration {
    pub(crate) fn hub(&self) -> &Arc<ExpiryHub> {
        &self.hub
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for ExpiryRegistration {
    fn drop(&mut self) {
        self.hub.remove(self.id);
    }
}

#[cfg(test)]
mod tests {
    use crate::delivery::{DeliveryFailure, OperationKind, ShutdownReason};
    use crate::owner_queue::{Event, OwnerLimits, Queue};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn limits(command_timeout: Duration) -> OwnerLimits {
        OwnerLimits {
            command_timeout,
            ..OwnerLimits::default()
        }
    }

    fn input(queue: &Arc<Queue>) -> crate::delivery::DeliveryReceipt {
        queue
            .submit(OperationKind::Input, 1, || Event::Input(Arc::from([1_u8])))
            .unwrap()
    }

    #[test]
    fn one_shared_worker_times_out_queued_commands_of_several_queues() {
        // No state owner consumes these queues: only the shared deadline
        // worker can settle their commands.
        let short = Queue::new(limits(Duration::from_millis(80)));
        let long = Queue::new(limits(Duration::from_millis(300)));
        let _short_expiry = short.register_expiry().unwrap();
        let _long_expiry = long.register_expiry().unwrap();
        let started = Instant::now();
        let short_receipt = input(&short);
        let long_receipt = input(&long);
        assert_eq!(
            short_receipt.wait_blocking().unwrap_err().failure,
            DeliveryFailure::Timeout
        );
        let short_elapsed = started.elapsed();
        assert_eq!(
            long_receipt.wait_blocking().unwrap_err().failure,
            DeliveryFailure::Timeout
        );
        let long_elapsed = started.elapsed();
        assert!(short_elapsed >= Duration::from_millis(80));
        assert!(
            short_elapsed < Duration::from_millis(280),
            "{short_elapsed:?}"
        );
        assert!(long_elapsed >= Duration::from_millis(300));
        assert!(long_elapsed < Duration::from_secs(2), "{long_elapsed:?}");
        assert_eq!(short.load().commands, 0);
        assert_eq!(long.load().commands, 0);
    }

    #[test]
    fn cancellation_settles_a_queued_command_promptly_as_cancelled() {
        let queue = Queue::new(limits(Duration::from_secs(30)));
        let _expiry = queue.register_expiry().unwrap();
        let receipt = input(&queue);
        let observer = receipt.observer();
        let started = Instant::now();
        receipt.cancel();
        while observer.result().is_none() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            observer.result().unwrap().unwrap_err().failure,
            DeliveryFailure::Cancelled
        );
        assert_eq!(queue.load().commands, 0);
    }

    #[test]
    fn closed_or_dropped_queues_leave_the_shared_table() {
        let closed = Queue::new(OwnerLimits::default());
        let closed_expiry = closed.register_expiry().unwrap();
        let dropped = Queue::new(OwnerLimits::default());
        let dropped_expiry = dropped.register_expiry().unwrap();
        let (hub, closed_id, dropped_id) = (
            Arc::clone(closed_expiry.hub()),
            closed_expiry.id(),
            dropped_expiry.id(),
        );
        closed.close(ShutdownReason::Requested);
        let started = Instant::now();
        while hub.contains(closed_id) {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(dropped_expiry);
        assert!(!hub.contains(dropped_id));
        drop((closed_expiry, closed, dropped));
    }
}
