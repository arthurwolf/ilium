//! One shared, directory-level change watcher for files that several readers
//! would otherwise poll on their own timers.
//!
//! Readers register the files (or directories) they care about and receive a
//! [`WatchToken`]. Before their next timer-driven `stat`/open they ask
//! [`FileWatchHandle::state`] whether anything happened to that path since the
//! token was taken. The answer is three-valued and costs one lock and one map
//! lookup, never a system call:
//!
//! * [`WatchState::Unchanged`]: the directory is watched reliably and no event
//!   touched the path since the token. The reader may keep its last result.
//! * [`WatchState::Changed`]: an event touched the path. The reader re-reads.
//! * [`WatchState::Unknown`]: the path is not (or no longer) watched -- the
//!   watcher is not running, the platform has no implementation, the kernel
//!   refused the watch (limit reached), the filesystem does not deliver events
//!   for remote writers (NFS, SMB, FUSE, ...), the directory was removed or
//!   renamed, or the safety poll caught a change the events missed. The reader
//!   keeps its own existing stat-gated behaviour.
//!
//! The ordering rule for readers: take the token *before* the `stat`/read it
//! describes. A change during the read then arrives after the token and is
//! reported as [`WatchState::Changed`] next time.
//!
//! On Linux the event source is inotify with one watch per directory (never
//! one per file), so a project directory holding hundreds of transcripts costs
//! one watch. Events for names nobody registered cost a hash lookup. No file is
//! `stat`-ed per event; lengths and change kinds are computed only when a
//! subscriber ([`FileWatchHandle::subscribe`]) wants them, at most once per
//! path per coalescing window. A slow safety poll (60 s by default) re-stats
//! every registered path, so a change the events missed is noticed and that
//! directory falls back to [`WatchState::Unknown`]. Entries nobody asked about
//! for a while expire, and an emptied directory watch is removed.
//!
//! Other platforms have no event source yet: [`FileWatcher::start`] fails and
//! every reader keeps polling.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// What happened to a watched path, as far as its metadata tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChangeKind {
    /// Same file, now longer.
    Appended,
    /// A different file now lives at the path, or the same one got shorter.
    Replaced,
    /// Nothing exists at the path any more.
    Removed,
    /// Something changed without a length or identity change (metadata, an
    /// in-place rewrite of equal length, or a child of a watched directory).
    Modified,
}

/// One change event, published to subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: FileChangeKind,
    /// Length after the change; `None` when the path no longer exists.
    pub length: Option<u64>,
}

/// Answer to "did this path change since my token?".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchState {
    Unchanged,
    Changed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Target {
    /// One name inside a watched directory (which need not exist yet).
    File,
    /// Every child of a watched directory.
    Directory,
}

/// Proof of what a reader saw: the watcher generation at the moment it
/// registered interest, taken before its `stat`/read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchToken {
    watcher: u64,
    path: PathBuf,
    target: Target,
    generation: u64,
}

impl WatchToken {
    /// The path this token describes.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Timing of one watcher.
#[derive(Clone, Copy, Debug)]
pub struct FileWatchConfig {
    /// How often every registered path is re-stated as a backstop.
    pub safety_poll: Duration,
    /// How long a burst of events accumulates before the next drain. Bounds
    /// the watcher's wakeups while agents write continuously.
    pub coalesce: Duration,
    /// An entry nobody registered or queried for this long is dropped.
    pub idle_expiry: Duration,
    /// How long a directory whose watch failed is not retried.
    pub retry_after_failure: Duration,
}

impl Default for FileWatchConfig {
    fn default() -> Self {
        Self {
            safety_poll: Duration::from_secs(60),
            coalesce: Duration::from_millis(200),
            idle_expiry: Duration::from_secs(15 * 60),
            retry_after_failure: Duration::from_secs(60),
        }
    }
}

/// Metadata the safety poll and the change classification compare.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: Option<SystemTime>,
    identity: Option<(u64, u64)>,
}

impl Stamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            Some((metadata.dev(), metadata.ino()))
        };
        #[cfg(not(unix))]
        let identity = None;
        if metadata.is_dir() {
            // A directory's own length and time change with its children,
            // which are reported through its own watch, not its parent's.
            return Self {
                length: 0,
                modified: None,
                identity,
            };
        }
        Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            identity,
        }
    }
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| Stamp::of(&metadata))
}

fn classify(previous: Option<&Stamp>, current: Option<&Stamp>) -> FileChangeKind {
    match (previous, current) {
        (_, None) => FileChangeKind::Removed,
        (None, Some(_)) => FileChangeKind::Replaced,
        (Some(previous), Some(current))
            if previous.identity != current.identity || current.length < previous.length =>
        {
            FileChangeKind::Replaced
        }
        (Some(previous), Some(current)) if current.length > previous.length => {
            FileChangeKind::Appended
        }
        _ => FileChangeKind::Modified,
    }
}

/// Portable view of one kernel event.
#[derive(Debug, PartialEq, Eq)]
struct RawEvent {
    wd: i32,
    kind: EventKind,
    name: Option<OsString>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    /// A child of the watched directory was created, changed, moved or removed.
    Child,
    /// The watched directory itself was removed, moved or unmounted.
    SelfGone,
    /// The kernel dropped the watch.
    Ignored,
    /// The kernel queue overflowed: events were lost.
    Overflow,
}

struct DirWatch {
    reliable: bool,
    /// Registered child name -> registered paths (one per spelling).
    files: HashMap<OsString, Vec<PathBuf>>,
    /// Registered whole-directory paths using this watch.
    directories: Vec<PathBuf>,
}

struct Entry {
    wd: i32,
    /// Generation of the last change that touched the path.
    changed_at: u64,
    last_used: Instant,
    /// Metadata as of generation `stamp_at`.
    stamp: Option<Stamp>,
    stamp_at: u64,
}

struct State {
    inotify: Option<Arc<sys::Inotify>>,
    generation: u64,
    dirs: HashMap<i32, DirWatch>,
    dir_wds: HashMap<PathBuf, i32>,
    failed_dirs: HashMap<PathBuf, Instant>,
    entries: HashMap<(PathBuf, Target), Entry>,
    subscribers: Vec<mpsc::Sender<FileChange>>,
    warned_failure: bool,
}

impl State {
    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    /// Drops a directory watch and every entry using it; returns their keys.
    fn forget_directory(&mut self, wd: i32) -> Vec<(PathBuf, Target)> {
        let Some(dir) = self.dirs.remove(&wd) else {
            return Vec::new();
        };
        self.dir_wds.retain(|_, watched| *watched != wd);
        let mut keys: Vec<(PathBuf, Target)> = dir
            .files
            .into_values()
            .flatten()
            .map(|path| (path, Target::File))
            .collect();
        keys.extend(
            dir.directories
                .into_iter()
                .map(|path| (path, Target::Directory)),
        );
        for key in &keys {
            self.entries.remove(key);
        }
        keys
    }

    fn remove_entry(&mut self, key: &(PathBuf, Target)) {
        let Some(entry) = self.entries.remove(key) else {
            return;
        };
        let Some(dir) = self.dirs.get_mut(&entry.wd) else {
            return;
        };
        match key.1 {
            Target::File => {
                if let Some(name) = key.0.file_name() {
                    if let Some(paths) = dir.files.get_mut(name) {
                        paths.retain(|path| *path != key.0);
                        if paths.is_empty() {
                            dir.files.remove(name);
                        }
                    }
                }
            }
            Target::Directory => dir.directories.retain(|path| *path != key.0),
        }
        if dir.files.is_empty() && dir.directories.is_empty() {
            self.dirs.remove(&entry.wd);
            self.dir_wds.retain(|_, watched| *watched != entry.wd);
            if let Some(inotify) = &self.inotify {
                inotify.remove(entry.wd);
            }
        }
    }

    fn publish(&mut self, changes: Vec<FileChange>) {
        if changes.is_empty() {
            return;
        }
        self.subscribers.retain(|subscriber| {
            changes
                .iter()
                .all(|change| subscriber.send(change.clone()).is_ok())
        });
    }
}

struct Shared {
    id: u64,
    config: FileWatchConfig,
    stopped: AtomicBool,
    state: Mutex<State>,
    /// Serializes draining the kernel queue so batches apply in order.
    drain: Mutex<()>,
    /// Reference point of `last_sync`.
    epoch: Instant,
    /// Microseconds after `epoch`, plus one, of the last query-side drain
    /// (zero: none yet).
    last_sync: AtomicU64,
}

static NEXT_WATCHER_ID: AtomicU64 = AtomicU64::new(1);

/// Queries closer together than this share one query-side drain: a reader
/// loop asking about many panes costs one `read(2)`, not one per pane.
const SYNC_INTERVAL: Duration = Duration::from_millis(2);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn observe(&self, path: &Path, target: Target) -> Option<WatchToken> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.lock();
        let state = &mut *guard;
        let inotify = Arc::clone(state.inotify.as_ref()?);
        let key = (path.to_path_buf(), target);
        if let Some(entry) = state.entries.get_mut(&key) {
            if !state.dirs.get(&entry.wd).is_some_and(|dir| dir.reliable) {
                return None;
            }
            entry.last_used = now;
            return Some(self.token(key, state.generation));
        }
        let (directory, name) = match target {
            Target::File => (path.parent()?, Some(path.file_name()?.to_os_string())),
            Target::Directory => (path, None),
        };
        if directory.as_os_str().is_empty() {
            return None;
        }
        let metadata = std::fs::symlink_metadata(path).ok();
        if metadata
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_symlink())
        {
            // Events name the link, not what it points at.
            return None;
        }
        if target == Target::Directory && !metadata.as_ref().is_some_and(|m| m.is_dir()) {
            return None;
        }
        let wd = match state.dir_wds.get(directory) {
            Some(wd) => *wd,
            None => {
                if state
                    .failed_dirs
                    .get(directory)
                    .is_some_and(|retry| now < *retry)
                {
                    return None;
                }
                let added = if sys::delivers_events(directory) {
                    // `add` on an already watched inode (another spelling of
                    // the same directory) returns the existing wd.
                    inotify.add(directory)
                } else {
                    Err(io::Error::other(
                        "filesystem does not report remote changes",
                    ))
                };
                let wd = match added {
                    Ok(wd) => wd,
                    Err(error) => {
                        self.refuse(state, directory, &error, now);
                        return None;
                    }
                };
                state.dir_wds.insert(directory.to_path_buf(), wd);
                state.dirs.entry(wd).or_insert_with(|| DirWatch {
                    reliable: true,
                    files: HashMap::new(),
                    directories: Vec::new(),
                });
                wd
            }
        };
        let dir = state.dirs.get_mut(&wd)?;
        if !dir.reliable {
            return None;
        }
        match name {
            Some(name) => dir.files.entry(name).or_default().push(path.to_path_buf()),
            None => dir.directories.push(path.to_path_buf()),
        }
        let generation = state.next_generation();
        state.entries.insert(
            key.clone(),
            Entry {
                wd,
                changed_at: generation,
                last_used: now,
                stamp: metadata.as_ref().map(Stamp::of),
                stamp_at: generation,
            },
        );
        Some(self.token(key, generation))
    }

    fn refuse(&self, state: &mut State, directory: &Path, error: &io::Error, now: Instant) {
        if !state.warned_failure {
            state.warned_failure = true;
            tracing::info!(
                directory = %directory.display(),
                %error,
                "file watcher cannot watch a directory; its readers keep polling"
            );
        }
        state.failed_dirs.insert(
            directory.to_path_buf(),
            now + self.config.retry_after_failure,
        );
    }

    fn token(&self, key: (PathBuf, Target), generation: u64) -> WatchToken {
        WatchToken {
            watcher: self.id,
            path: key.0,
            target: key.1,
            generation,
        }
    }

    /// Applies events still queued in the kernel before a query, so an answer
    /// never lags a write by the watcher thread's coalescing window. One
    /// non-blocking `read(2)` (usually `EAGAIN`) per `SYNC_INTERVAL`.
    fn sync(&self) {
        let now = u64::try_from(self.epoch.elapsed().as_micros())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1);
        let last = self.last_sync.load(Ordering::Acquire);
        let interval = u64::try_from(SYNC_INTERVAL.as_micros()).unwrap_or(u64::MAX);
        if last != 0 && now.saturating_sub(last) < interval {
            return;
        }
        if self
            .last_sync
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Another query is draining right now.
            return;
        }
        let inotify = self.lock().inotify.clone();
        if let Some(inotify) = inotify {
            let mut buffer = [0_u8; 4096];
            self.drain(&inotify, &mut buffer);
        }
    }

    fn state(&self, token: &WatchToken) -> WatchState {
        if token.watcher != self.id || self.stopped.load(Ordering::Acquire) {
            return WatchState::Unknown;
        }
        self.sync();
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(entry) = state.entries.get_mut(&(token.path.clone(), token.target)) else {
            return WatchState::Unknown;
        };
        if !state.dirs.get(&entry.wd).is_some_and(|dir| dir.reliable) {
            return WatchState::Unknown;
        }
        entry.last_used = Instant::now();
        if entry.changed_at > token.generation {
            WatchState::Changed
        } else {
            WatchState::Unchanged
        }
    }

    /// Reads every queued kernel event and applies it.
    fn drain(&self, inotify: &sys::Inotify, buffer: &mut [u8]) {
        let _serial = self
            .drain
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut events = Vec::new();
        inotify.drain(buffer, &mut events);
        self.apply(events);
    }

    fn apply(&self, events: Vec<RawEvent>) {
        if events.is_empty() {
            return;
        }
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut dirty: Vec<(PathBuf, Target)> = Vec::new();
        let generation = state.next_generation();
        for event in events {
            match event.kind {
                EventKind::Overflow => {
                    for (key, entry) in state.entries.iter_mut() {
                        entry.changed_at = generation;
                        dirty.push(key.clone());
                    }
                }
                EventKind::Ignored => dirty.extend(state.forget_directory(event.wd)),
                EventKind::SelfGone => {
                    // A moved directory keeps its watch on the new location.
                    if let Some(inotify) = &state.inotify {
                        inotify.remove(event.wd);
                    }
                    dirty.extend(state.forget_directory(event.wd));
                }
                EventKind::Child => {
                    let Some(dir) = state.dirs.get(&event.wd) else {
                        continue;
                    };
                    let mut hit: Vec<(PathBuf, Target)> = dir
                        .directories
                        .iter()
                        .map(|path| (path.clone(), Target::Directory))
                        .collect();
                    if let Some(paths) = event.name.as_ref().and_then(|name| dir.files.get(name)) {
                        hit.extend(paths.iter().map(|path| (path.clone(), Target::File)));
                    }
                    for key in hit {
                        if let Some(entry) = state.entries.get_mut(&key) {
                            entry.changed_at = generation;
                        }
                        dirty.push(key);
                    }
                }
            }
        }
        if state.subscribers.is_empty() || dirty.is_empty() {
            return;
        }
        dirty.sort();
        dirty.dedup();
        let previous: Vec<((PathBuf, Target), Option<Stamp>)> = dirty
            .into_iter()
            .map(|key| {
                let stamp = state
                    .entries
                    .get(&key)
                    .and_then(|entry| entry.stamp.clone());
                (key, stamp)
            })
            .collect();
        drop(guard);
        let observed: Vec<_> = previous
            .into_iter()
            .map(|(key, previous)| {
                let current = stamp_of(&key.0);
                (key, previous, current)
            })
            .collect();
        let mut state = self.lock();
        let mut changes = Vec::with_capacity(observed.len());
        for (key, previous, current) in observed {
            let kind = match key.1 {
                Target::File => classify(previous.as_ref(), current.as_ref()),
                Target::Directory if current.is_none() => FileChangeKind::Removed,
                Target::Directory => FileChangeKind::Modified,
            };
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.stamp = current.clone();
                entry.stamp_at = generation;
            }
            changes.push(FileChange {
                path: key.0,
                kind,
                length: current.map(|stamp| stamp.length),
            });
        }
        state.publish(changes);
    }

    /// Backstop: re-stat every registered path, treat a change no event
    /// explained as proof that the directory's events are unreliable, and
    /// expire entries nobody uses any more.
    fn safety_poll(&self, inotify: &sys::Inotify, buffer: &mut [u8]) {
        self.drain(inotify, buffer);
        let (snapshot, poll_generation) = {
            let state = self.lock();
            let snapshot: Vec<_> = state
                .entries
                .iter()
                .map(|(key, entry)| (key.clone(), entry.stamp.clone(), entry.stamp_at))
                .collect();
            (snapshot, state.generation)
        };
        let observed: Vec<_> = snapshot
            .into_iter()
            .filter_map(|(key, stamp, stamp_at)| {
                let current = stamp_of(&key.0);
                (current != stamp).then_some((key, stamp, stamp_at, current))
            })
            .collect();
        // Events for writes that raced the stats above are applied first, so
        // they explain their change instead of looking missed.
        self.drain(inotify, buffer);
        let now = Instant::now();
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut unreliable = Vec::new();
        let mut changes = Vec::new();
        for (key, stamp, stamp_at, current) in observed {
            let Some(entry) = state.entries.get_mut(&key) else {
                continue;
            };
            if entry.changed_at <= stamp_at {
                unreliable.push(entry.wd);
                changes.push(FileChange {
                    path: key.0.clone(),
                    kind: classify(stamp.as_ref(), current.as_ref()),
                    length: current.as_ref().map(|stamp| stamp.length),
                });
            }
            entry.stamp = current;
            entry.stamp_at = poll_generation;
        }
        if !unreliable.is_empty() {
            let generation = state.next_generation();
            for wd in &unreliable {
                if let Some(dir) = state.dirs.get_mut(wd) {
                    dir.reliable = false;
                }
            }
            for entry in state.entries.values_mut() {
                if unreliable.contains(&entry.wd) {
                    entry.changed_at = generation;
                }
            }
            if !state.warned_failure {
                state.warned_failure = true;
                tracing::info!(
                    "file watcher missed a change; that directory's readers keep polling"
                );
            }
        }
        state.publish(changes);
        if let Some(cutoff) = now.checked_sub(self.config.idle_expiry) {
            let expired: Vec<_> = state
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_used <= cutoff)
                .map(|(key, _)| key.clone())
                .collect();
            for key in expired {
                state.remove_entry(&key);
            }
        }
        state.failed_dirs.retain(|_, retry| *retry > now);
    }
}

/// Cloneable, query-side view of a running [`FileWatcher`]. Once the owner is
/// dropped every query answers [`WatchState::Unknown`] and registration fails.
#[derive(Clone)]
pub struct FileWatchHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for FileWatchHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileWatchHandle")
            .field("id", &self.shared.id)
            .field("running", &self.is_running())
            .finish()
    }
}

impl FileWatchHandle {
    /// Registers interest in one file name (it may not exist yet) and returns
    /// the token to take *before* stat-ing or reading it. `None` means the
    /// path cannot be watched; keep polling it.
    pub fn observe_file(&self, path: &Path) -> Option<WatchToken> {
        self.shared.observe(path, Target::File)
    }

    /// Registers interest in every child of an existing directory (creation,
    /// removal, renames and writes of its direct children).
    pub fn observe_directory(&self, path: &Path) -> Option<WatchToken> {
        self.shared.observe(path, Target::Directory)
    }

    /// Whether the token's path changed since the token was taken.
    pub fn state(&self, token: &WatchToken) -> WatchState {
        self.shared.state(token)
    }

    /// Receives a [`FileChange`] for every change of a registered path, with
    /// its kind and new length, at most once per coalescing window.
    pub fn subscribe(&self) -> mpsc::Receiver<FileChange> {
        let (sender, receiver) = mpsc::channel();
        let mut state = self.shared.lock();
        if state.inotify.is_some() {
            state.subscribers.push(sender);
        }
        receiver
    }

    pub fn is_running(&self) -> bool {
        !self.shared.stopped.load(Ordering::Acquire)
    }
}

/// Owner of the watcher thread. Dropping it stops and joins the thread and
/// releases every kernel watch.
pub struct FileWatcher {
    handle: FileWatchHandle,
    wake: Arc<sys::Wake>,
    thread: Option<JoinHandle<()>>,
}

impl FileWatcher {
    /// Starts the watcher thread. Fails where no event source exists (other
    /// platforms, inotify instance limit); callers then keep polling.
    pub fn start(config: FileWatchConfig) -> io::Result<Self> {
        let inotify = Arc::new(sys::Inotify::open()?);
        let wake = Arc::new(sys::Wake::new()?);
        let shared = Arc::new(Shared {
            id: NEXT_WATCHER_ID.fetch_add(1, Ordering::Relaxed),
            config,
            stopped: AtomicBool::new(false),
            state: Mutex::new(State {
                inotify: Some(Arc::clone(&inotify)),
                generation: 0,
                dirs: HashMap::new(),
                dir_wds: HashMap::new(),
                failed_dirs: HashMap::new(),
                entries: HashMap::new(),
                subscribers: Vec::new(),
                warned_failure: false,
            }),
            drain: Mutex::new(()),
            epoch: Instant::now(),
            last_sync: AtomicU64::new(0),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            let wake = Arc::clone(&wake);
            std::thread::Builder::new()
                .name("ilium-file-watch".into())
                .spawn(move || run(&shared, &inotify, &wake))?
        };
        Ok(Self {
            handle: FileWatchHandle { shared },
            wake,
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> FileWatchHandle {
        self.handle.clone()
    }

    /// Runs one safety poll now on the caller's thread.
    #[cfg(test)]
    fn poll_now(&self) {
        let inotify = self.handle.shared.lock().inotify.clone();
        if let Some(inotify) = inotify {
            let mut buffer = vec![0; 64 * 1024];
            self.handle.shared.safety_poll(&inotify, &mut buffer);
        }
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.handle.shared.stopped.store(true, Ordering::Release);
        self.wake.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let mut state = self.handle.shared.lock();
        // Closing the instance (with the last `Arc`) releases every watch.
        state.inotify = None;
        state.dirs.clear();
        state.dir_wds.clear();
        state.entries.clear();
        state.subscribers.clear();
    }
}

fn run(shared: &Shared, inotify: &sys::Inotify, wake: &sys::Wake) {
    let mut buffer = vec![0; 64 * 1024];
    let mut next_poll = Instant::now() + shared.config.safety_poll;
    loop {
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        let timeout = next_poll.saturating_duration_since(Instant::now());
        let ready = sys::wait(Some(inotify), wake, timeout);
        if ready.woken {
            wake.clear();
        }
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        if ready.events {
            shared.drain(inotify, &mut buffer);
            // Let a burst of writes accumulate before the next drain.
            if sys::wait(None, wake, shared.config.coalesce).woken {
                wake.clear();
            }
        }
        if Instant::now() >= next_poll {
            shared.safety_poll(inotify, &mut buffer);
            next_poll = Instant::now() + shared.config.safety_poll;
        }
    }
}

struct Ready {
    woken: bool,
    events: bool,
}

#[cfg(target_os = "linux")]
mod sys {
    use super::{EventKind, RawEvent, Ready};
    use std::ffi::{CString, OsString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::time::Duration;

    const MASK: u32 = libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR
        | libc::IN_EXCL_UNLINK;

    pub(super) struct Inotify(OwnedFd);

    impl Inotify {
        pub(super) fn open() -> io::Result<Self> {
            // SAFETY: a plain system call without pointer arguments.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the successful call returned a descriptor nobody else owns.
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub(super) fn add(&self, directory: &Path) -> io::Result<i32> {
            let path = CString::new(directory.as_os_str().as_bytes())?;
            // SAFETY: `path` is a valid NUL-terminated string for the call.
            let wd = unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), path.as_ptr(), MASK) };
            if wd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(wd)
        }

        pub(super) fn remove(&self, wd: i32) {
            // SAFETY: a plain system call; an already removed wd yields EINVAL.
            unsafe {
                libc::inotify_rm_watch(self.0.as_raw_fd(), wd);
            }
        }

        /// Reads every queued event without blocking.
        pub(super) fn drain(&self, buffer: &mut [u8], events: &mut Vec<RawEvent>) {
            loop {
                // SAFETY: `buffer` is writable memory of the given length.
                let read = unsafe {
                    libc::read(self.0.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
                };
                if read < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                if read == 0 {
                    return;
                }
                parse(&buffer[..read as usize], events);
            }
        }
    }

    pub(super) fn parse(bytes: &[u8], events: &mut Vec<RawEvent>) {
        const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
        let mut offset = 0;
        while offset + HEADER <= bytes.len() {
            // SAFETY: HEADER bytes at `offset` are in bounds, and
            // `read_unaligned` has no alignment requirement.
            let header: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast()) };
            let name_start = offset + HEADER;
            let name_end = name_start + header.len as usize;
            if name_end > bytes.len() {
                return;
            }
            let name = bytes[name_start..name_end]
                .split(|byte| *byte == 0)
                .next()
                .filter(|name| !name.is_empty())
                .map(|name| OsString::from_vec(name.to_vec()));
            events.push(RawEvent {
                wd: header.wd,
                kind: kind_of(header.mask),
                name,
            });
            offset = name_end;
        }
    }

    fn kind_of(mask: u32) -> EventKind {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            EventKind::Overflow
        } else if mask & libc::IN_IGNORED != 0 {
            EventKind::Ignored
        } else if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT) != 0 {
            EventKind::SelfGone
        } else {
            EventKind::Child
        }
    }

    /// An eventfd the owner signals to stop the thread.
    pub(super) struct Wake(OwnedFd);

    impl Wake {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: a plain system call without pointer arguments.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the successful call returned a descriptor nobody else owns.
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub(super) fn signal(&self) {
            let one: u64 = 1;
            // SAFETY: writes the 8 bytes of `one`, as eventfd requires.
            unsafe {
                libc::write(
                    self.0.as_raw_fd(),
                    (&one as *const u64).cast(),
                    std::mem::size_of::<u64>(),
                );
            }
        }

        pub(super) fn clear(&self) {
            let mut value: u64 = 0;
            // SAFETY: reads 8 bytes into `value`, as eventfd requires.
            unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    (&mut value as *mut u64).cast(),
                    std::mem::size_of::<u64>(),
                );
            }
        }
    }

    pub(super) fn wait(watch: Option<&Inotify>, wake: &Wake, timeout: Duration) -> Ready {
        let mut fds = [
            libc::pollfd {
                fd: wake.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                // A negative descriptor is ignored by poll(2).
                fd: watch.map_or(-1, |watch| watch.0.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let milliseconds = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fds` holds exactly two initialized pollfd entries.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), 2, milliseconds) };
        if result <= 0 {
            return Ready {
                woken: false,
                events: false,
            };
        }
        Ready {
            woken: fds[0].revents != 0,
            events: fds[1].revents != 0,
        }
    }

    /// Whether inotify sees every change of files in `directory`. Network and
    /// FUSE filesystems accept watches but stay silent for remote writers.
    pub(super) fn delivers_events(directory: &Path) -> bool {
        const SILENT: [u32; 16] = [
            0x6969,      // NFS
            0x517B,      // SMB
            0xFF53_4D42, // CIFS
            0xFE53_4D42, // SMB2
            0x6573_5546, // FUSE
            0x0102_1997, // 9P
            0x00C3_6400, // Ceph
            0x5346_414F, // AFS
            0x6B41_4653, // kAFS
            0x7375_7245, // Coda
            0x564C,      // NCP
            0x786F_4256, // vboxsf
            0x1366_1366, // OrangeFS
            0x0116_1970, // GFS2
            0x7461_636F, // OCFS2
            0x0BD0_0BD0, // Lustre
        ];
        let Ok(path) = CString::new(directory.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: an all-zero statfs is a valid out-parameter.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is NUL-terminated and `stat` is writable.
        if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
            return false;
        }
        // Filesystem magic numbers are 32-bit values.
        let magic = stat.f_type as u32;
        !SILENT.contains(&magic)
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use super::{RawEvent, Ready};
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    pub(super) struct Inotify;

    impl Inotify {
        pub(super) fn open() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no file-change event source on this platform",
            ))
        }

        pub(super) fn add(&self, _directory: &Path) -> io::Result<i32> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }

        pub(super) fn remove(&self, _wd: i32) {}

        pub(super) fn drain(&self, _buffer: &mut [u8], _events: &mut Vec<RawEvent>) {}
    }

    pub(super) struct Wake;

    impl Wake {
        pub(super) fn new() -> io::Result<Self> {
            Ok(Self)
        }

        pub(super) fn signal(&self) {}

        pub(super) fn clear(&self) {}
    }

    pub(super) fn wait(_watch: Option<&Inotify>, _wake: &Wake, timeout: Duration) -> Ready {
        std::thread::sleep(timeout.min(Duration::from_millis(100)));
        Ready {
            woken: false,
            events: false,
        }
    }

    pub(super) fn delivers_events(_directory: &Path) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(length: u64, inode: u64) -> Stamp {
        Stamp {
            length,
            modified: None,
            identity: Some((1, inode)),
        }
    }

    #[test]
    fn classification_follows_length_and_identity() {
        let before = stamp(10, 7);
        assert_eq!(
            classify(Some(&before), Some(&stamp(20, 7))),
            FileChangeKind::Appended
        );
        assert_eq!(
            classify(Some(&before), Some(&stamp(5, 7))),
            FileChangeKind::Replaced
        );
        assert_eq!(
            classify(Some(&before), Some(&stamp(20, 8))),
            FileChangeKind::Replaced
        );
        assert_eq!(
            classify(Some(&before), Some(&stamp(10, 7))),
            FileChangeKind::Modified
        );
        assert_eq!(classify(Some(&before), None), FileChangeKind::Removed);
        assert_eq!(classify(None, Some(&before)), FileChangeKind::Replaced);
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::*;
        use std::io::Write;

        const WAIT: Duration = Duration::from_secs(10);

        fn watcher() -> FileWatcher {
            FileWatcher::start(FileWatchConfig {
                // Safety polls run only through `poll_now` in these tests.
                safety_poll: Duration::from_secs(3600),
                coalesce: Duration::from_millis(5),
                idle_expiry: Duration::from_secs(3600),
                retry_after_failure: Duration::from_secs(3600),
            })
            .unwrap()
        }

        fn next_for(receiver: &mpsc::Receiver<FileChange>, path: &Path) -> FileChange {
            let deadline = Instant::now() + WAIT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let change = receiver.recv_timeout(left).expect("change event");
                if change.path == path {
                    return change;
                }
            }
        }

        #[test]
        fn append_is_reported_with_its_new_length() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"one\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            let token = handle.observe_file(&path).unwrap();
            assert_eq!(handle.state(&token), WatchState::Unchanged);
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"two\n").unwrap();
            let change = next_for(&changes, &path);
            assert_eq!(change.kind, FileChangeKind::Appended);
            assert_eq!(change.length, Some(8));
            assert_eq!(handle.state(&token), WatchState::Changed);
            let fresh = handle.observe_file(&path).unwrap();
            assert_eq!(handle.state(&fresh), WatchState::Unchanged);
        }

        #[test]
        fn unrelated_names_in_the_same_directory_are_ignored() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("watched.jsonl");
            let other = directory.path().join("other.jsonl");
            std::fs::write(&path, b"a\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            let token = handle.observe_file(&path).unwrap();
            std::fs::write(&other, b"noise\n").unwrap();
            // The watched file's own change is the first one published.
            std::fs::write(&path, b"a\nb\n").unwrap();
            let first = changes.recv_timeout(WAIT).unwrap();
            assert_eq!(first.path, path);
            assert_eq!(handle.state(&token), WatchState::Changed);
        }

        #[test]
        fn replacement_by_rename_is_reported() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("observation.json");
            std::fs::write(&path, b"{\"model\":\"a\"}").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            let token = handle.observe_file(&path).unwrap();
            let temporary = directory.path().join("observation.json.tmp");
            std::fs::write(&temporary, b"{\"model\":\"bb\"}").unwrap();
            std::fs::rename(&temporary, &path).unwrap();
            let change = next_for(&changes, &path);
            assert_eq!(change.kind, FileChangeKind::Replaced);
            assert_eq!(handle.state(&token), WatchState::Changed);
        }

        #[test]
        fn removal_and_creation_of_a_name_are_reported() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            let token = handle.observe_file(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let change = next_for(&changes, &path);
            assert_eq!(change.kind, FileChangeKind::Removed);
            assert_eq!(change.length, None);
            assert_eq!(handle.state(&token), WatchState::Changed);

            // An absent name can be watched; its creation counts as a change.
            let absent = handle.observe_file(&path).unwrap();
            assert_eq!(handle.state(&absent), WatchState::Unchanged);
            std::fs::write(&path, b"new\n").unwrap();
            let change = next_for(&changes, &path);
            assert_eq!(change.kind, FileChangeKind::Replaced);
            assert_eq!(handle.state(&absent), WatchState::Changed);
        }

        #[test]
        fn directory_tokens_see_writes_of_any_child() {
            let directory = tempfile::tempdir().unwrap();
            let subagents = directory.path().join("subagents");
            std::fs::create_dir(&subagents).unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            let token = handle.observe_directory(&subagents).unwrap();
            assert_eq!(handle.state(&token), WatchState::Unchanged);
            std::fs::write(subagents.join("agent-1.jsonl"), b"{}\n").unwrap();
            let change = next_for(&changes, &subagents);
            assert_eq!(change.kind, FileChangeKind::Modified);
            assert_eq!(handle.state(&token), WatchState::Changed);
        }

        #[test]
        fn a_query_sees_a_write_before_the_watcher_thread_wakes() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            // A coalescing window far longer than the test: only the
            // query-side drain can apply the event in time.
            let watcher = FileWatcher::start(FileWatchConfig {
                safety_poll: Duration::from_secs(3600),
                coalesce: Duration::from_secs(3600),
                idle_expiry: Duration::from_secs(3600),
                retry_after_failure: Duration::from_secs(3600),
            })
            .unwrap();
            let handle = watcher.handle();
            let token = handle.observe_file(&path).unwrap();
            // Park the thread in its coalescing wait with an unrelated write.
            let other = directory.path().join("other.jsonl");
            std::fs::write(&other, b"x\n").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(handle.state(&token), WatchState::Unchanged);
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"y\n")
                .unwrap();
            std::thread::sleep(SYNC_INTERVAL * 2);
            assert_eq!(handle.state(&token), WatchState::Changed);
        }

        #[test]
        fn a_file_token_on_a_directory_ignores_its_children_in_the_safety_poll() {
            let directory = tempfile::tempdir().unwrap();
            let session = directory.path().join("session");
            std::fs::create_dir(&session).unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let token = handle.observe_file(&session).unwrap();
            // Its own mtime moves, with no event on the parent's watch.
            std::fs::write(session.join("child.jsonl"), b"{}\n").unwrap();
            watcher.poll_now();
            assert_eq!(handle.state(&token), WatchState::Unchanged);
        }

        #[test]
        fn unwatchable_paths_and_a_stopped_watcher_answer_unknown() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            // A missing directory cannot be watched: the caller keeps polling.
            assert!(handle
                .observe_file(&directory.path().join("missing").join("a.jsonl"))
                .is_none());
            assert!(handle.observe_directory(&path).is_none());
            let token = handle.observe_file(&path).unwrap();
            drop(watcher);
            assert!(!handle.is_running());
            assert_eq!(handle.state(&token), WatchState::Unknown);
            assert!(handle.observe_file(&path).is_none());
        }

        #[test]
        fn a_change_the_events_missed_makes_the_directory_fall_back() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let token = handle.observe_file(&path).unwrap();
            // Pretend the last known metadata differs without any event, as
            // on a filesystem whose events stay silent.
            {
                let mut state = handle.shared.lock();
                let entry = state
                    .entries
                    .get_mut(&(path.clone(), Target::File))
                    .unwrap();
                entry.stamp = Some(Stamp {
                    length: 999,
                    modified: None,
                    identity: None,
                });
            }
            watcher.poll_now();
            assert_eq!(handle.state(&token), WatchState::Unknown);
            assert!(handle.observe_file(&path).is_none());
        }

        #[test]
        fn the_safety_poll_keeps_explained_changes_reliable() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            let watcher = watcher();
            let handle = watcher.handle();
            let changes = handle.subscribe();
            handle.observe_file(&path).unwrap();
            std::fs::write(&path, b"x\ny\n").unwrap();
            next_for(&changes, &path);
            watcher.poll_now();
            let token = handle.observe_file(&path).unwrap();
            assert_eq!(handle.state(&token), WatchState::Unchanged);
        }

        #[test]
        fn idle_entries_expire_and_release_their_directory() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("session.jsonl");
            std::fs::write(&path, b"x\n").unwrap();
            let watcher = FileWatcher::start(FileWatchConfig {
                safety_poll: Duration::from_secs(3600),
                coalesce: Duration::from_millis(5),
                idle_expiry: Duration::ZERO,
                retry_after_failure: Duration::from_secs(3600),
            })
            .unwrap();
            let handle = watcher.handle();
            let token = handle.observe_file(&path).unwrap();
            watcher.poll_now();
            assert_eq!(handle.state(&token), WatchState::Unknown);
            assert!(handle.shared.lock().dirs.is_empty());
            // Re-registering starts a new watch whose old tokens stay stale.
            let fresh = handle.observe_file(&path).unwrap();
            assert_eq!(handle.state(&fresh), WatchState::Unchanged);
            assert_eq!(handle.state(&token), WatchState::Changed);
        }

        #[test]
        fn kernel_event_records_parse_with_and_without_names() {
            fn record(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
                let padded = if name.is_empty() {
                    0
                } else {
                    (name.len() + 1).div_ceil(16) * 16
                };
                let mut bytes = Vec::new();
                bytes.extend_from_slice(&wd.to_ne_bytes());
                bytes.extend_from_slice(&mask.to_ne_bytes());
                bytes.extend_from_slice(&0u32.to_ne_bytes());
                bytes.extend_from_slice(&(padded as u32).to_ne_bytes());
                let mut name = name.to_vec();
                name.resize(padded, 0);
                bytes.extend_from_slice(&name);
                bytes
            }
            let mut bytes = record(3, libc::IN_MODIFY, b"a.jsonl");
            bytes.extend(record(3, libc::IN_IGNORED, b""));
            bytes.extend(record(-1, libc::IN_Q_OVERFLOW, b""));
            let mut events = Vec::new();
            super::super::sys::parse(&bytes, &mut events);
            assert_eq!(
                events,
                vec![
                    RawEvent {
                        wd: 3,
                        kind: EventKind::Child,
                        name: Some(OsString::from("a.jsonl")),
                    },
                    RawEvent {
                        wd: 3,
                        kind: EventKind::Ignored,
                        name: None,
                    },
                    RawEvent {
                        wd: -1,
                        kind: EventKind::Overflow,
                        name: None,
                    },
                ]
            );
        }
    }
}
