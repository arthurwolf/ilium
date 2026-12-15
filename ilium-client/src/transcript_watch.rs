//! The client's one shared transcript-change watcher (CPU research item B1).
//!
//! Several readers poll the same agent files on their own timers: the
//! last-prompt banner, Claude goals, model icons and session statistics. Each
//! used to `stat` (and often open and verify) its file every few seconds even
//! when nothing was written. [`ilium_platform::file_watch`] watches each
//! directory once; a reader records a [`WatchStamp`] *before* its read and,
//! before the next timer-driven read, skips the whole job while the stamp says
//! [`WatchStamp::unchanged`]. Whenever the watcher cannot vouch for a path
//! (not running, other platform, watch limit, network filesystem, missed
//! event) the stamp is not "unchanged" and the reader keeps its existing
//! stat-gated behaviour, so nothing is ever staler than before.
//!
//! The watcher lives for one client run: [`TranscriptWatchOwner`] is held by
//! `run_inner` and stops and joins the watcher thread when dropped. Unit tests
//! never start one, so every reader behaves exactly as without the watcher
//! unless a test injects a handle explicitly ([`WatchStamp::with_handle`]).
//!
//! Event-driven consumers can use [`current`] and
//! [`ilium_platform::file_watch::FileWatchHandle::subscribe`] to receive
//! appended / replaced / removed events with the new length for every path
//! some reader registered.

use ilium_platform::file_watch::{
    FileWatchConfig, FileWatchHandle, FileWatcher, WatchState, WatchToken,
};
use std::path::Path;
use std::sync::RwLock;

static CURRENT: RwLock<Option<FileWatchHandle>> = RwLock::new(None);

/// The running watcher, if this client started one.
pub(crate) fn current() -> Option<FileWatchHandle> {
    CURRENT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Owns the watcher thread for one client run.
pub(crate) struct TranscriptWatchOwner {
    watcher: Option<FileWatcher>,
}

impl TranscriptWatchOwner {
    /// Starts the watcher and publishes its handle to every reader. A watcher
    /// that cannot start leaves every reader on its existing polling.
    pub(crate) fn start() -> Self {
        match FileWatcher::start(FileWatchConfig::default()) {
            Ok(watcher) => {
                *CURRENT
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(watcher.handle());
                Self {
                    watcher: Some(watcher),
                }
            }
            Err(error) => {
                tracing::info!(%error, "transcript watcher unavailable; readers keep polling");
                Self { watcher: None }
            }
        }
    }
}

impl Drop for TranscriptWatchOwner {
    fn drop(&mut self) {
        if self.watcher.is_some() {
            *CURRENT
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        // Dropping the watcher stops and joins its thread.
        self.watcher.take();
    }
}

/// What one read covered, as watcher tokens taken before that read.
///
/// `unchanged()` is true only when a watcher vouched for every registered
/// path and none of them changed since; anything else (no watcher, a path
/// that could not be watched, nothing registered) means "read as before".
#[derive(Clone, Debug, Default)]
pub(crate) struct WatchStamp {
    handle: Option<FileWatchHandle>,
    tokens: Vec<WatchToken>,
    incomplete: bool,
}

impl WatchStamp {
    /// Starts a stamp against the client's running watcher.
    pub(crate) fn begin() -> Self {
        Self::with_handle(current())
    }

    /// Starts a stamp against an explicit watcher (tests inject one here).
    pub(crate) fn with_handle(handle: Option<FileWatchHandle>) -> Self {
        Self {
            incomplete: handle.is_none(),
            handle,
            tokens: Vec::new(),
        }
    }

    /// Covers one file name (it may not exist yet). Call before reading it.
    pub(crate) fn file(&mut self, path: &Path) {
        let token = self
            .handle
            .as_ref()
            .and_then(|handle| handle.observe_file(path));
        self.push(token);
    }

    /// Covers every child of an existing directory. Call before listing it.
    pub(crate) fn directory(&mut self, path: &Path) {
        let token = self
            .handle
            .as_ref()
            .and_then(|handle| handle.observe_directory(path));
        self.push(token);
    }

    fn push(&mut self, token: Option<WatchToken>) {
        match token {
            Some(token) => self.tokens.push(token),
            None => self.incomplete = true,
        }
    }

    /// Gives up on this stamp: the reader keeps its own checks.
    pub(crate) fn invalidate(&mut self) {
        self.incomplete = true;
    }

    pub(crate) fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Whether every covered path is still exactly as the read saw it.
    pub(crate) fn unchanged(&self) -> bool {
        if self.incomplete || self.tokens.is_empty() {
            return false;
        }
        let Some(handle) = self.handle.as_ref() else {
            return false;
        };
        self.tokens
            .iter()
            .all(|token| handle.state(token) == WatchState::Unchanged)
    }

    /// Whether this stamp covers `path` as a file.
    pub(crate) fn covers(&self, path: &Path) -> bool {
        self.tokens.iter().any(|token| token.path() == path)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn watcher() -> FileWatcher {
        FileWatcher::start(FileWatchConfig {
            safety_poll: Duration::from_secs(3600),
            coalesce: Duration::from_millis(5),
            idle_expiry: Duration::from_secs(3600),
            retry_after_failure: Duration::from_secs(3600),
        })
        .unwrap()
    }

    #[test]
    fn a_stamp_without_a_watcher_never_claims_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.jsonl");
        std::fs::write(&path, b"x\n").unwrap();
        let mut stamp = WatchStamp::with_handle(None);
        stamp.file(&path);
        assert!(!stamp.unchanged());
        assert!(!WatchStamp::default().unchanged());
    }

    #[test]
    fn a_stamp_is_unchanged_until_any_covered_path_changes() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("a.jsonl");
        let subagents = directory.path().join("a").join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(&transcript, b"x\n").unwrap();
        let watcher = watcher();
        let changes = watcher.handle().subscribe();
        let mut stamp = WatchStamp::with_handle(Some(watcher.handle()));
        stamp.file(&transcript);
        stamp.directory(&subagents);
        assert!(stamp.unchanged());
        assert!(stamp.covers(&transcript));
        std::fs::write(subagents.join("agent.jsonl"), b"{}\n").unwrap();
        changes.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!stamp.unchanged());
    }

    #[test]
    fn one_unwatchable_path_makes_the_whole_stamp_fall_back() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("a.jsonl");
        std::fs::write(&transcript, b"x\n").unwrap();
        let watcher = watcher();
        let mut stamp = WatchStamp::with_handle(Some(watcher.handle()));
        stamp.file(&transcript);
        stamp.file(&directory.path().join("missing").join("b.jsonl"));
        assert!(!stamp.unchanged());
    }
}
