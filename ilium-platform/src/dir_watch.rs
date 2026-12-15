//! Non-recursive directory change notification, shared by many owners.
//!
//! One [`DirWatcher`] owns one OS notification handle and one reader thread.
//! Callers register directories under an opaque `u64` token and are called
//! back with the token when something directly inside a directory is created,
//! deleted, moved or finished being written. Events carry no file names and are
//! not exact: they are a "something may have changed, look again" signal, so
//! callers debounce and re-inspect.
//!
//! Linux uses inotify. Elsewhere [`DirWatcher::new`] reports
//! [`std::io::ErrorKind::Unsupported`] and callers keep their polling timer, as
//! they must also do whenever registration fails (watch limit exhausted, path
//! gone). Dropping the watcher stops and joins its reader thread.

use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    const MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_CLOSE_WRITE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;

    #[derive(Default)]
    struct Registry {
        /// Watch descriptor -> tokens interested in it. The kernel returns the
        /// same descriptor when two tokens watch the same directory.
        by_descriptor: HashMap<i32, HashSet<u64>>,
        by_token: HashMap<u64, HashSet<i32>>,
    }

    pub struct DirWatcher {
        inotify: i32,
        stop: i32,
        registry: Arc<Mutex<Registry>>,
        thread: Option<JoinHandle<()>>,
    }

    fn lock(registry: &Mutex<Registry>) -> std::sync::MutexGuard<'_, Registry> {
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    impl DirWatcher {
        pub fn new(on_change: impl Fn(u64) + Send + 'static) -> io::Result<Self> {
            // SAFETY: plain syscalls with constant flags; results are checked.
            let inotify = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if inotify < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: as above.
            let stop = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
            if stop < 0 {
                let error = io::Error::last_os_error();
                // SAFETY: `inotify` is a descriptor we just opened.
                unsafe { libc::close(inotify) };
                return Err(error);
            }
            let registry = Arc::new(Mutex::new(Registry::default()));
            let thread_registry = Arc::clone(&registry);
            let spawned = std::thread::Builder::new()
                .name("ilium-dir-watch".into())
                .spawn(move || read_loop(inotify, stop, &thread_registry, &on_change));
            match spawned {
                Ok(thread) => Ok(Self {
                    inotify,
                    stop,
                    registry,
                    thread: Some(thread),
                }),
                Err(error) => {
                    // SAFETY: descriptors opened above and not yet shared.
                    unsafe {
                        libc::close(inotify);
                        libc::close(stop);
                    }
                    Err(error)
                }
            }
        }

        pub fn add(&self, directory: &Path, token: u64) -> io::Result<()> {
            let path = CString::new(directory.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
            // Hold the lock across the syscall so the reader thread cannot see
            // an event for a descriptor that is not yet registered.
            let mut registry = lock(&self.registry);
            // SAFETY: `path` is a valid NUL-terminated string; fd is open.
            let descriptor = unsafe { libc::inotify_add_watch(self.inotify, path.as_ptr(), MASK) };
            if descriptor < 0 {
                return Err(io::Error::last_os_error());
            }
            registry
                .by_descriptor
                .entry(descriptor)
                .or_default()
                .insert(token);
            registry
                .by_token
                .entry(token)
                .or_default()
                .insert(descriptor);
            Ok(())
        }

        pub fn remove_token(&self, token: u64) {
            let mut registry = lock(&self.registry);
            let Some(descriptors) = registry.by_token.remove(&token) else {
                return;
            };
            for descriptor in descriptors {
                let now_unused =
                    registry
                        .by_descriptor
                        .get_mut(&descriptor)
                        .is_some_and(|tokens| {
                            tokens.remove(&token);
                            tokens.is_empty()
                        });
                if now_unused {
                    registry.by_descriptor.remove(&descriptor);
                    // SAFETY: fd is open; a stale descriptor only yields EINVAL.
                    unsafe { libc::inotify_rm_watch(self.inotify, descriptor) };
                }
            }
        }

        pub fn watched_directories(&self) -> usize {
            lock(&self.registry).by_descriptor.len()
        }
    }

    impl Drop for DirWatcher {
        fn drop(&mut self) {
            let one = 1_u64.to_ne_bytes();
            // SAFETY: writes 8 bytes to our own eventfd to wake the reader.
            unsafe { libc::write(self.stop, one.as_ptr().cast(), one.len()) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            // SAFETY: the reader has exited; we are the sole owner.
            unsafe {
                libc::close(self.inotify);
                libc::close(self.stop);
            }
        }
    }

    fn read_loop(inotify: i32, stop: i32, registry: &Mutex<Registry>, on_change: &dyn Fn(u64)) {
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: inotify,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid array of two pollfd structures.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if fds[1].revents != 0 {
                return;
            }
            if fds[0].revents == 0 {
                continue;
            }
            // SAFETY: reads into a buffer we own, bounded by its length.
            let length = unsafe { libc::read(inotify, buffer.as_mut_ptr().cast(), buffer.len()) };
            if length <= 0 {
                continue;
            }
            let mut tokens = HashSet::<u64>::new();
            let mut overflow = false;
            let mut offset = 0_usize;
            let length = length as usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            while offset + header <= length {
                // SAFETY: the kernel writes whole events; bounds checked above.
                // Unaligned read because the buffer is a byte array.
                let event = unsafe {
                    std::ptr::read_unaligned(
                        buffer.as_ptr().add(offset).cast::<libc::inotify_event>(),
                    )
                };
                offset += header + event.len as usize;
                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                    continue;
                }
                let guard = lock(registry);
                if let Some(interested) = guard.by_descriptor.get(&event.wd) {
                    tokens.extend(interested.iter().copied());
                }
            }
            if overflow {
                tokens.extend(lock(registry).by_token.keys().copied());
            }
            for token in tokens {
                on_change(token);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;
    use std::path::Path;

    pub struct DirWatcher;

    impl DirWatcher {
        pub fn new(_on_change: impl Fn(u64) + Send + 'static) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "directory watching is only implemented on Linux",
            ))
        }
        pub fn add(&self, _directory: &Path, _token: u64) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        pub fn remove_token(&self, _token: u64) {}
        pub fn watched_directories(&self) -> usize {
            0
        }
    }
}

/// Shared non-recursive directory watcher; see the module documentation.
pub struct DirWatcher(imp::DirWatcher);

impl DirWatcher {
    /// Start a watcher whose reader thread calls `on_change(token)` (from that
    /// thread, so it must be quick and non-blocking) when a watched directory
    /// changes. Duplicate tokens within one burst of kernel events are merged.
    pub fn new(on_change: impl Fn(u64) + Send + 'static) -> io::Result<Self> {
        imp::DirWatcher::new(on_change).map(Self)
    }

    /// Watch `directory` (not its subdirectories) on behalf of `token`.
    pub fn add(&self, directory: &Path, token: u64) -> io::Result<()> {
        self.0.add(directory, token)
    }

    /// Drop every watch registered under `token`.
    pub fn remove_token(&self, token: u64) {
        self.0.remove_token(token);
    }

    /// Number of distinct kernel watches currently held.
    pub fn watched_directories(&self) -> usize {
        self.0.watched_directories()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn reports_create_and_stops_after_remove() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (sender, receiver) = mpsc::channel();
        let watcher = DirWatcher::new(move |token| {
            let _ = sender.send(token);
        })
        .expect("watcher");
        watcher.add(dir.path(), 7).expect("add");
        std::fs::write(dir.path().join("a"), b"x").expect("write");
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(7));
        // One write raises several events (create, modify, close-write); let
        // the rest of that burst arrive before the token is removed.
        while receiver.recv_timeout(Duration::from_millis(300)).is_ok() {}
        watcher.remove_token(7);
        assert_eq!(watcher.watched_directories(), 0);
        std::fs::write(dir.path().join("b"), b"x").expect("write");
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn shared_directory_notifies_each_token_and_drop_joins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (sender, receiver) = mpsc::channel();
        let watcher = DirWatcher::new(move |token| {
            let _ = sender.send(token);
        })
        .expect("watcher");
        watcher.add(dir.path(), 1).expect("add");
        watcher.add(dir.path(), 2).expect("add");
        assert_eq!(watcher.watched_directories(), 1);
        std::fs::write(dir.path().join("a"), b"x").expect("write");
        let mut seen = vec![
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("first"),
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("second"),
        ];
        seen.sort_unstable();
        assert_eq!(seen, vec![1, 2]);
        watcher.remove_token(1);
        assert_eq!(watcher.watched_directories(), 1);
        drop(watcher);
    }

    #[test]
    fn missing_directory_is_an_error() {
        let watcher = DirWatcher::new(|_| {}).expect("watcher");
        assert!(watcher
            .add(Path::new("/nonexistent/ilium-dir-watch"), 1)
            .is_err());
    }
}
