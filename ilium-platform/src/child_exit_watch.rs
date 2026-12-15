//! Sleeping until any of many child processes exits, or a shared worker is
//! asked to look again, without a periodic timer.
//!
//! On Linux (5.3+) a pidfd becomes readable when its process exits, and an
//! eventfd carries the "wake" request, so one `poll(2)` over every watched
//! pidfd plus the eventfd sleeps for exactly as long as nothing happens. One
//! shared reaper thread can therefore watch every PTY child of the process.
//! Where pidfds are unavailable (other platforms, old kernels, `ENOSYS`/`EPERM`
//! from a sandbox) [`ChildExitWatch::open`] returns an error and the caller
//! keeps bounded polling for that child; [`WakeSignal`] still works there, so
//! the shared thread can block on wakes and timers alone.
//!
//! The watch never reaps: the caller still queries the child's status itself
//! after an exit is reported, so exit-status reporting is unchanged. A pidfd
//! stays readable after exit, so a caller must stop passing a watch that has
//! reported its exit (drop it), or the next wait returns immediately again.

use std::io;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A level-triggered wake request that a blocked [`ExitPoller::wait`] sees.
    pub struct WakeSignal {
        event: Option<OwnedFd>,
    }

    impl WakeSignal {
        /// Creates the signal. If the eventfd cannot be created the signal is
        /// inert and [`ExitPoller::wait`] degrades to timed waits.
        pub fn new() -> Self {
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            let event = (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
            Self { event }
        }

        /// Whether wakes are delivered. An inert signal cannot interrupt an
        /// indefinite wait, so callers must bound their sleeps.
        pub fn is_active(&self) -> bool {
            self.event.is_some()
        }

        /// Makes the next (or current) wait return with `woken = true`.
        pub fn wake(&self) {
            if let Some(event) = &self.event {
                let one: u64 = 1;
                // A full counter (EAGAIN) already means "woken".
                unsafe {
                    libc::write(event.as_raw_fd(), (&one as *const u64).cast(), 8);
                }
            }
        }

        /// Clears a pending wake request.
        pub fn drain(&self) {
            if let Some(event) = &self.event {
                let mut value: u64 = 0;
                unsafe {
                    libc::read(event.as_raw_fd(), (&mut value as *mut u64).cast(), 8);
                }
            }
        }
    }

    /// A pidfd for one child process.
    pub struct ChildExitWatch {
        pidfd: OwnedFd,
    }

    impl ChildExitWatch {
        /// Opens a pidfd. Call it while the child is still unreaped (a zombie
        /// still owns its process id); the caller must query the child's
        /// status after opening to close the already-exited case.
        pub fn open(process_id: u32) -> io::Result<Self> {
            let process_id = libc::pid_t::try_from(process_id)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            if process_id <= 0 {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, process_id, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::c_int::try_from(fd)
                .map_err(|_| io::Error::other("pidfd does not fit in file descriptor"))?;
            Ok(Self {
                pidfd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }
    }

    /// Reusable buffers for one waiting thread.
    #[derive(Default)]
    pub struct ExitPoller {
        descriptors: Vec<libc::pollfd>,
        keys: Vec<usize>,
    }

    impl ExitPoller {
        /// Blocks until a watched process exits, `wake` fires, or `timeout`
        /// elapses (`None` waits indefinitely). The keys of exited watches are
        /// appended to `exited`. Returns `true` when the wake signal fired; the
        /// signal is drained before returning, so a wake that arrives after
        /// this call returns is seen by the next call.
        pub fn wait<'a>(
            &mut self,
            wake: &WakeSignal,
            watches: impl IntoIterator<Item = (usize, &'a ChildExitWatch)>,
            timeout: Option<Duration>,
            exited: &mut Vec<usize>,
        ) -> bool {
            self.descriptors.clear();
            self.keys.clear();
            let wake_fd = wake.event.as_ref().map(|event| event.as_raw_fd());
            // An inert wake signal must never block forever.
            let timeout = match (wake_fd, timeout) {
                (None, None) => Some(Duration::from_millis(50)),
                (_, timeout) => timeout,
            };
            if let Some(fd) = wake_fd {
                self.descriptors.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let first_watch = self.descriptors.len();
            for (key, watch) in watches {
                self.descriptors.push(libc::pollfd {
                    fd: watch.pidfd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                self.keys.push(key);
            }
            let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
            loop {
                let milliseconds = match deadline {
                    None => -1,
                    Some(deadline) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            0
                        } else {
                            // Round up so a sub-millisecond remainder does not spin.
                            i32::try_from(remaining.as_millis().saturating_add(1))
                                .unwrap_or(i32::MAX)
                        }
                    }
                };
                let count = libc::nfds_t::try_from(self.descriptors.len()).unwrap_or(0);
                let ready =
                    unsafe { libc::poll(self.descriptors.as_mut_ptr(), count, milliseconds) };
                if ready < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    // Unexpected poll failure: report a wake so the caller
                    // re-queries every child instead of blocking forever.
                    wake.drain();
                    return true;
                }
                let woken = wake_fd.is_some() && self.descriptors[0].revents != 0;
                if woken {
                    wake.drain();
                }
                for (index, descriptor) in self.descriptors[first_watch..].iter().enumerate() {
                    if descriptor.revents != 0 {
                        exited.push(self.keys[index]);
                    }
                }
                if ready > 0 || deadline.is_some() {
                    return woken;
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    use std::sync::{Condvar, Mutex};

    /// A condition-variable wake request; there are no pidfds on this
    /// platform, so shared waiters block on wakes and timers alone.
    pub struct WakeSignal {
        woken: Mutex<bool>,
        changed: Condvar,
    }

    impl WakeSignal {
        pub fn new() -> Self {
            Self {
                woken: Mutex::new(false),
                changed: Condvar::new(),
            }
        }
        pub fn is_active(&self) -> bool {
            true
        }
        pub fn wake(&self) {
            *self.woken.lock().unwrap_or_else(|error| error.into_inner()) = true;
            self.changed.notify_all();
        }
        pub fn drain(&self) {
            *self.woken.lock().unwrap_or_else(|error| error.into_inner()) = false;
        }
    }

    /// Never constructible on this platform.
    pub struct ChildExitWatch(());

    impl ChildExitWatch {
        pub fn open(_process_id: u32) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    #[derive(Default)]
    pub struct ExitPoller;

    impl ExitPoller {
        pub fn wait<'a>(
            &mut self,
            wake: &WakeSignal,
            _watches: impl IntoIterator<Item = (usize, &'a ChildExitWatch)>,
            timeout: Option<Duration>,
            _exited: &mut Vec<usize>,
        ) -> bool {
            let woken = wake.woken.lock().unwrap_or_else(|error| error.into_inner());
            let mut woken = match timeout {
                None => wake
                    .changed
                    .wait_while(woken, |woken| !*woken)
                    .unwrap_or_else(|error| error.into_inner()),
                Some(timeout) => {
                    wake.changed
                        .wait_timeout_while(woken, timeout, |woken| !*woken)
                        .unwrap_or_else(|error| error.into_inner())
                        .0
                }
            };
            std::mem::replace(&mut *woken, false)
        }
    }
}

pub use imp::{ChildExitWatch, ExitPoller, WakeSignal};

impl Default for WakeSignal {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn exit_is_reported_promptly_and_timeout_and_wake_work() {
        let wake = Arc::new(WakeSignal::new());
        let mut poller = ExitPoller::default();
        let mut exited = Vec::new();
        let mut child = Command::new("sleep").arg("0.3").spawn().unwrap();
        let watch = ChildExitWatch::open(child.id()).unwrap();
        assert!(!poller.wait(
            &wake,
            [(7, &watch)],
            Some(Duration::from_millis(50)),
            &mut exited
        ));
        assert!(exited.is_empty());
        let waker = Arc::clone(&wake);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            waker.wake();
        });
        assert!(poller.wait(&wake, [(7, &watch)], None, &mut exited));
        assert!(exited.is_empty());
        thread.join().unwrap();
        let started = Instant::now();
        assert!(!poller.wait(&wake, [(7, &watch)], None, &mut exited));
        assert_eq!(exited, vec![7]);
        assert!(started.elapsed() < Duration::from_millis(500));
        child.wait().unwrap();
    }

    #[test]
    fn one_wait_watches_many_children_and_reports_only_the_exited_one() {
        let wake = WakeSignal::new();
        let mut poller = ExitPoller::default();
        let mut long = Command::new("sleep").arg("30").spawn().unwrap();
        let mut short = Command::new("sleep").arg("0.1").spawn().unwrap();
        let long_watch = ChildExitWatch::open(long.id()).unwrap();
        let short_watch = ChildExitWatch::open(short.id()).unwrap();
        let mut exited = Vec::new();
        let started = Instant::now();
        while exited.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(3));
            poller.wait(
                &wake,
                [(1, &long_watch), (2, &short_watch)],
                Some(Duration::from_secs(3)),
                &mut exited,
            );
        }
        assert_eq!(exited, vec![2]);
        long.kill().unwrap();
        long.wait().unwrap();
        short.wait().unwrap();
    }

    #[test]
    fn process_id_zero_is_refused() {
        assert!(ChildExitWatch::open(0).is_err());
    }
}
