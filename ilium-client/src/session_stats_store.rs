//! Per-pane cache and background worker for [`crate::session_stats`].
//!
//! Parsing a transcript can mean reading gigabytes, so it never runs on the
//! UI thread. Bounded jobs on the shared I/O bank read only the bytes
//! appended since the previous pass (the [`StatsAccumulator`] is handed back
//! and forth between the store and the worker) and posts snapshots over a
//! channel that the UI tick drains. While a large file is still being scanned
//! the worker also posts partial snapshots, so the popover fills in live.

use ilium_execution::{Client, Job, JobContext, JobCost, JobOutcome, JobPoll, Lane, Receipt};
use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
use ilium_agent_session::TranscriptLocator;
use ilium_core::{AgentClass, NodeId};

use crate::session_stats::{SessionStats, StatsAccumulator};

#[path = "session_stats_persistence.rs"]
mod persistent_cache;

#[path = "session_stats_source.rs"]
mod source;

#[cfg(test)]
#[path = "session_stats_cache_tests.rs"]
mod persistent_cache_tests;

/// Minimum spacing between background refreshes of one open popover. The
/// transcript is append-only and refreshes are incremental, so this only
/// bounds how quickly new activity shows up.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// Transcript readers allowed at once. One slot belongs to the background cost
/// overlay (see `MAX_CONCURRENT_STATS_WORKERS`), the rest stay free so an open
/// statistics dialog never waits behind multi-gigabyte background reads.
const MAX_STATS_PASSES: usize = 3;

/// Panes whose statistics are retained at once (each may hold up to 32 MiB).
const MAX_STATS_ENTRIES: usize = 16;

/// Everything the worker needs to find and read one pane's transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsRequest {
    /// Server-verified main transcript, revalidated by the admitted reader.
    pub transcript_hint: Option<PathBuf>,
    pub class: AgentClass,
    pub session_id: String,
    pub project_path: PathBuf,
    pub home: PathBuf,
}

/// What the popover can say about a pane's data right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    /// Nothing requested yet.
    Idle,
    /// A pass is running; `done`/`total` are bytes of the transcript.
    Loading { done: u64, total: u64 },
    /// The last pass finished; the cached snapshot is current as of then.
    Ready,
    /// No transcript could be read; the reason is shown verbatim.
    Unavailable(String),
}

/// One pane's cached statistics.
#[derive(Debug)]
pub struct StatsEntry {
    pub stats: Option<Arc<SessionStats>>,
    pub state: LoadState,
    accumulator: Option<Box<StatsAccumulator>>,
    transcript_path: Option<PathBuf>,
    request: StatsRequest,
    generation: u64,
    in_flight: bool,
    last_started: Option<Instant>,
    /// Shared-watcher tokens taken before the last finished pass read its
    /// inputs (Claude only); see `request_refresh_with_priority`.
    watch: crate::transcript_watch::WatchStamp,
    // Request and resolved path outlive every finite read envelope.
    _context_storage: Option<Arc<ilium_execution::StorageAdmission>>,
}

enum StatsEvent {
    Progress {
        pane_id: NodeId,
        request: StatsRequest,
        generation: u64,
        stats: SessionStats,
        done: u64,
        total: u64,
    },
    Finished {
        pane_id: NodeId,
        request: StatsRequest,
        generation: u64,
        path: PathBuf,
        accumulator: Box<StatsAccumulator>,
        stats: SessionStats,
        watch: crate::transcript_watch::WatchStamp,
    },
    Failed {
        pane_id: NodeId,
        request: StatsRequest,
        generation: u64,
        message: String,
    },
}

/// The store the app owns; see the module documentation.
pub struct SessionStatsStore {
    entries: HashMap<NodeId, StatsEntry>,
    client: Option<Client>,
    passes: Vec<ActivePass>,
    #[cfg(test)]
    events_tx: SyncSender<StatsEvent>,
    #[cfg(test)]
    events_rx: Receiver<StatsEvent>,
    next_generation: u64,
    diagnostic: Option<String>,
    cache_pressure: Option<CachePressure>,
    storage_quota: ilium_execution::QuotaGroup,
    /// A private transcript watcher instead of the client-wide one.
    #[cfg(test)]
    watch_for_test: Option<ilium_platform::file_watch::FileWatchHandle>,
}

/// A capacity observation remains relevant only while its pane lacks a slot.
struct CachePressure {
    pane_id: NodeId,
    message: String,
}

impl std::fmt::Debug for SessionStatsStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionStatsStore")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl Default for SessionStatsStore {
    fn default() -> Self {
        #[cfg(test)]
        let (events_tx, events_rx) = sync_channel(8);
        Self {
            entries: HashMap::new(),
            client: {
                #[cfg(test)]
                {
                    Some(crate::execution::test_client())
                }
                #[cfg(not(test))]
                {
                    None
                }
            },
            passes: Vec::new(),
            #[cfg(test)]
            events_tx,
            #[cfg(test)]
            events_rx,
            next_generation: 0,
            diagnostic: None,
            cache_pressure: None,
            storage_quota: crate::execution::process_quota(),
            #[cfg(test)]
            watch_for_test: None,
        }
    }
}

struct ActivePass {
    pane_id: NodeId,
    request: StatsRequest,
    generation: u64,
    progress: Arc<Mutex<Option<StatsEvent>>>,
    receipt: Receipt<StatsPass>,
}
struct StatsPass {
    pane_id: NodeId,
    request: StatsRequest,
    generation: u64,
    known_path: Option<PathBuf>,
    accumulator: Option<Box<StatsAccumulator>>,
    progress: Arc<Mutex<Option<StatsEvent>>>,
    storage: crate::session_stats::StatsRetention,
    storage_quota: ilium_execution::QuotaGroup,
    /// Watcher tokens the pass extends before reading each input.
    watch: crate::transcript_watch::WatchStamp,
}
impl Job for StatsPass {
    type Output = StatsEvent;
    type Error = String;
    fn run(self, context: JobContext) -> Result<StatsEvent, String> {
        run_pass(self, context)
    }
}
impl SessionStatsStore {
    pub(crate) fn diagnostic(&self) -> Option<&str> {
        self.diagnostic.as_deref().or_else(|| {
            self.cache_pressure
                .as_ref()
                .filter(|pressure| {
                    self.entries.len() >= MAX_STATS_ENTRIES
                        && !self.entries.contains_key(&pressure.pane_id)
                })
                .map(|pressure| pressure.message.as_str())
        })
    }
    /// Retire a resolved observation rather than allowing it to resurface after
    /// a later, unrelated cache refill.
    fn clear_resolved_cache_pressure(&mut self) {
        if self.cache_pressure.as_ref().is_some_and(|pressure| {
            self.entries.len() < MAX_STATS_ENTRIES || self.entries.contains_key(&pressure.pane_id)
        }) {
            self.cache_pressure = None;
        }
    }

    pub(crate) fn configure_execution(&mut self, client: Client) {
        self.client = Some(client);
    }
    pub(crate) fn cancel_pending(&mut self) {
        for pass in &self.passes {
            pass.receipt.cancel();
        }
    }

    /// Transcript readers currently running.
    pub fn in_flight_count(&self) -> usize {
        self.passes.len()
    }

    pub fn entry(&self, pane_id: NodeId) -> Option<&StatsEntry> {
        self.entries.get(&pane_id)
    }

    /// Hides a cache as soon as provider or transcript ownership changes.
    pub fn matching_entry(&self, pane_id: NodeId, request: &StatsRequest) -> Option<&StatsEntry> {
        self.entry(pane_id)
            .filter(|entry| entry.request == *request)
    }

    /// Shared bounded execution client used for deriving compact statistics.
    pub(crate) fn execution_client(&self) -> Option<Client> {
        self.client.clone()
    }

    /// Whether the matching pane's bounded transcript pass is still active.
    pub(crate) fn matching_in_flight(&self, pane_id: NodeId, request: &StatsRequest) -> bool {
        self.matching_entry(pane_id, request)
            .is_some_and(|entry| entry.in_flight)
    }

    /// Reconciles current live or historical transcript owners before results
    /// are drained. In-flight work for removed owners cannot revive a cache.
    pub fn reconcile_contexts(&mut self, contexts: &HashMap<NodeId, StatsRequest>) -> bool {
        let previous = self.entries.len();
        self.entries
            .retain(|pane_id, entry| contexts.get(pane_id) == Some(&entry.request));
        self.clear_resolved_cache_pressure();
        for pass in &self.passes {
            if contexts.get(&pass.pane_id) != Some(&pass.request) {
                pass.receipt.cancel();
            }
        }
        previous != self.entries.len()
    }

    /// Seeds a finished snapshot for a pane, for tests of consumers that must
    /// not start a transcript worker.
    #[cfg(test)]
    pub(crate) fn insert_ready_for_test(&mut self, pane_id: NodeId, stats: Arc<SessionStats>) {
        self.entries.insert(
            pane_id,
            StatsEntry {
                stats: Some(stats),
                state: LoadState::Ready,
                accumulator: None,
                transcript_path: None,
                request: StatsRequest {
                    transcript_hint: None,
                    class: AgentClass::Codex,
                    session_id: String::new(),
                    project_path: PathBuf::new(),
                    home: PathBuf::new(),
                },
                generation: 0,
                in_flight: false,
                last_started: None,
                watch: Default::default(),
                _context_storage: None,
            },
        );
    }

    /// Seeds an explicitly attributed snapshot without starting filesystem I/O.
    #[cfg(test)]
    pub fn insert_ready_for_request_for_test(
        &mut self,
        pane_id: NodeId,
        request: StatsRequest,
        stats: Arc<SessionStats>,
    ) {
        self.insert_ready_for_test(pane_id, stats);
        if let Some(entry) = self.entries.get_mut(&pane_id) {
            entry.request = request;
        }
    }

    /// Drops one pane's cache, e.g. when the pane is gone or its agent
    /// session changed so the old totals no longer apply.
    pub fn forget(&mut self, pane_id: NodeId) {
        self.entries.remove(&pane_id);
        self.clear_resolved_cache_pressure();
        for pass in &self.passes {
            if pass.pane_id == pane_id {
                pass.receipt.cancel();
            }
        }
    }

    /// Drops the cache of every pane `is_live` rejects, so entries for closed
    /// panes do not accumulate.
    pub fn retain_panes(&mut self, is_live: impl Fn(NodeId) -> bool) {
        self.entries.retain(|pane_id, _| is_live(*pane_id));
        self.clear_resolved_cache_pressure();
        for pass in &self.passes {
            if !is_live(pass.pane_id) {
                pass.receipt.cancel();
            }
        }
    }

    /// Starts a background pass for `pane_id` unless one is already running or
    /// the last one started less than [`REFRESH_INTERVAL`] ago. Returns
    /// whether a worker was launched.
    /// A stamp against the client-wide transcript watcher.
    fn begin_watch(&self) -> crate::transcript_watch::WatchStamp {
        #[cfg(test)]
        if let Some(handle) = &self.watch_for_test {
            return crate::transcript_watch::WatchStamp::with_handle(Some(handle.clone()));
        }
        crate::transcript_watch::WatchStamp::begin()
    }

    pub fn request_refresh(
        &mut self,
        pane_id: NodeId,
        request: StatsRequest,
        now: Instant,
    ) -> bool {
        self.request_refresh_with_priority(pane_id, request, now, false)
    }

    /// Like [`Self::request_refresh`], for a pane the user is looking at. When
    /// the cache is full the least recently refreshed idle entry of a pane
    /// nobody is viewing gives up its slot, so an open dialog is never left
    /// waiting for a statistics entry that background refreshes will not free.
    pub fn request_refresh_interactive(
        &mut self,
        pane_id: NodeId,
        request: StatsRequest,
        now: Instant,
    ) -> bool {
        self.request_refresh_with_priority(pane_id, request, now, true)
    }

    fn request_refresh_with_priority(
        &mut self,
        pane_id: NodeId,
        request: StatsRequest,
        now: Instant,
        is_interactive: bool,
    ) -> bool {
        self.clear_resolved_cache_pressure();
        if self.passes.len() >= MAX_STATS_PASSES {
            return false;
        }
        if self.entries.len() >= MAX_STATS_ENTRIES && !self.entries.contains_key(&pane_id) {
            let victim = is_interactive
                .then(|| {
                    self.entries
                        .iter()
                        .filter(|(_, entry)| !entry.in_flight)
                        .min_by_key(|(_, entry)| entry.last_started)
                        .map(|(id, _)| *id)
                })
                .flatten();
            match victim {
                Some(victim) => {
                    self.entries.remove(&victim);
                    self.clear_resolved_cache_pressure();
                }
                None => {
                    self.diagnostic = None;
                    self.cache_pressure = Some(CachePressure {
                        pane_id,
                        message: format!(
                            "Statistics {} refresh deferred for pane {}: cache entries {}/{}, active read passes {}/{}. Cached statistics remain available; opening a statistics popover prioritizes its pane. This is a cache admission observation, not a server responsiveness measurement.",
                            if is_interactive { "interactive" } else { "background" },
                            pane_id.0, self.entries.len(), MAX_STATS_ENTRIES,
                            self.passes.len(), MAX_STATS_PASSES,
                        ),
                    });
                    return false;
                }
            }
        }
        if request.session_id.capacity() > 64 * 1024
            || request.project_path.capacity() > 64 * 1024
            || request.home.capacity() > 64 * 1024
            || request
                .transcript_hint
                .as_ref()
                .is_some_and(|path| path.capacity() > 64 * 1024)
            || matches!(&request.class, AgentClass::Other(name) if name.capacity() > 64 * 1024)
        {
            self.diagnostic = Some("Statistics context exceeds retained bounds".into());
            return false;
        }
        let Some(client) = self.client.clone() else {
            self.diagnostic = Some("Statistics worker unavailable".into());
            return false;
        };
        let context_bytes = 128 * 1024
            + request.session_id.capacity()
            + request.home.capacity()
            + request
                .transcript_hint
                .as_ref()
                .map_or(0, |path| path.capacity())
            + request.project_path.capacity()
            + match &request.class {
                AgentClass::Other(name) => name.capacity(),
                _ => 0,
            };
        let context_storage = match self.storage_quota.reserve_external_storage(context_bytes) {
            Ok(storage) => Arc::new(storage),
            Err(reason) => {
                let message = format!("Statistics context storage admission: {reason:?}");
                self.diagnostic = Some(message.clone());
                // A refusal other than momentary contention would otherwise leave
                // the dialog on "Reading the session transcript" for good.
                if reason != ilium_execution::RejectReason::Busy {
                    let entry = self.entries.entry(pane_id).or_insert_with(|| StatsEntry {
                        stats: None,
                        state: LoadState::Idle,
                        accumulator: None,
                        transcript_path: None,
                        request: request.clone(),
                        generation: 0,
                        in_flight: false,
                        last_started: None,
                        watch: Default::default(),
                        _context_storage: None,
                    });
                    if entry.stats.is_none() && entry.request == request {
                        entry.state = LoadState::Unavailable(message);
                    }
                }
                return false;
            }
        };
        let watch = self.begin_watch();
        let entry = self.entries.entry(pane_id).or_insert_with(|| StatsEntry {
            stats: None,
            state: LoadState::Idle,
            accumulator: None,
            transcript_path: None,
            request: request.clone(),
            generation: 0,
            in_flight: false,
            last_started: None,
            watch: Default::default(),
            _context_storage: Some(Arc::clone(&context_storage)),
        });
        // Provider, session and transcript-store ownership all fence the cache,
        // including the incremental accumulator and resolved path.
        if entry.request != request {
            *entry = StatsEntry {
                stats: None,
                state: LoadState::Idle,
                accumulator: None,
                transcript_path: None,
                request: request.clone(),
                generation: 0,
                in_flight: false,
                last_started: None,
                watch: Default::default(),
                _context_storage: Some(Arc::clone(&context_storage)),
            };
        }
        if entry.in_flight {
            return false;
        }
        if entry
            .last_started
            .is_some_and(|started| now.duration_since(started) < REFRESH_INTERVAL)
        {
            return false;
        }
        // Shared transcript watcher (B1): the transcript, its session
        // directory and every sub-agent directory are unchanged since the
        // last finished pass, so a background pass would read nothing new.
        // Interactive refreshes (an open dialog, weekly usage) always run.
        if !is_interactive
            && entry.state == LoadState::Ready
            && entry.accumulator.is_some()
            && entry.watch.unchanged()
        {
            return false;
        }
        let Some(generation) = self.next_generation.checked_add(1) else {
            return false;
        };
        self.next_generation = generation;
        entry.generation = generation;
        entry.in_flight = true;
        entry.last_started = Some(now);
        if entry.stats.is_none() {
            entry.state = LoadState::Loading { done: 0, total: 0 };
        }

        let storage = match self
            .storage_quota
            .reserve_external_storage(32 * 1024 * 1024)
        {
            Ok(storage) => crate::session_stats::StatsRetention::new(Arc::new(storage)),
            Err(reason) => {
                entry.in_flight = false;
                entry.last_started = None;
                entry.state =
                    LoadState::Unavailable(format!("Statistics storage admission: {reason:?}"));
                return false;
            }
        };
        let progress = Arc::new(Mutex::new(None));
        let job = StatsPass {
            pane_id,
            request: request.clone(),
            generation,
            known_path: entry.transcript_path.clone(),
            accumulator: entry.accumulator.take(),
            progress: Arc::clone(&progress),
            storage,
            storage_quota: self.storage_quota.clone(),
            watch,
        };
        match client.try_submit(
            Lane::Io,
            // The pass streams the transcript through a 1 MiB reader and 1 MiB
            // line buffer; retained statistics are charged separately as
            // external storage. Declaring more only starves the shared 512 MiB
            // input budget (history scan, cost overlay) of admissions.
            JobCost {
                input_bytes: 16 * 1024 * 1024,
                result_bytes: 1024 * 1024,
            },
            job,
        ) {
            Ok(receipt) => self.passes.push(ActivePass {
                pane_id,
                request,
                generation,
                progress,
                receipt,
            }),
            Err(rejected) => {
                entry.accumulator = rejected.value.accumulator;
                entry.in_flight = false;
                entry.last_started = None;
                entry.state = LoadState::Unavailable(format!(
                    "Statistics admission: {:?}; refresh retained for retry",
                    rejected.reason
                ));
                return false;
            }
        }

        self.diagnostic = None;
        true
    }

    /// Applies every finished or partial result. Returns whether anything a
    /// viewer could see changed.
    pub fn drain_events(&mut self) -> bool {
        let mut changed = false;
        #[cfg(test)]
        while let Ok(event) = self.events_rx.try_recv() {
            changed |= self.apply(event);
        }
        let mut events = Vec::new();
        self.passes.retain_mut(|pass| {
            if let Ok(mut progress) = pass.progress.try_lock() {
                if let Some(event) = progress.take() {
                    events.push(event);
                }
            }
            match pass.receipt.try_take() {
                JobPoll::Pending => true,
                JobPoll::Ready(outcome) => {
                    let (outcome, hold) = outcome.into_parts();
                    let event = match outcome {
                        JobOutcome::Finished(Ok(event)) => event,
                        JobOutcome::Finished(Err(message)) => StatsEvent::Failed {
                            pane_id: pass.pane_id,
                            request: pass.request.clone(),
                            generation: pass.generation,
                            message,
                        },
                        _ => StatsEvent::Failed {
                            pane_id: pass.pane_id,
                            request: pass.request.clone(),
                            generation: pass.generation,
                            message: "Statistics pass cancelled or failed; totals are incomplete"
                                .into(),
                        },
                    };
                    drop(hold);
                    events.push(event);
                    false
                }
                _ => {
                    events.push(StatsEvent::Failed {
                        pane_id: pass.pane_id,
                        request: pass.request.clone(),
                        generation: pass.generation,
                        message: "Statistics receipt lost; totals are incomplete".into(),
                    });
                    false
                }
            }
        });
        for event in events {
            changed |= self.apply(event);
        }

        changed
    }

    fn apply(&mut self, event: StatsEvent) -> bool {
        match event {
            StatsEvent::Progress {
                pane_id,
                request,
                generation,
                stats,
                done,
                total,
            } => {
                let Some(entry) = self.live_entry(pane_id, &request, generation) else {
                    return false;
                };
                entry.stats = Some(Arc::new(stats));
                entry.state = LoadState::Loading { done, total };
                true
            }
            StatsEvent::Finished {
                pane_id,
                request,
                generation,
                path,
                accumulator,
                stats,
                watch,
            } => {
                let Some(entry) = self.live_entry(pane_id, &request, generation) else {
                    return false;
                };
                entry.in_flight = false;
                entry.watch = watch;
                entry.transcript_path = Some(path);
                entry.accumulator = Some(accumulator);
                entry.stats = Some(Arc::new(stats));
                entry.state = LoadState::Ready;
                true
            }
            StatsEvent::Failed {
                pane_id,
                request,
                generation,
                message,
            } => {
                let Some(entry) = self.live_entry(pane_id, &request, generation) else {
                    return false;
                };
                entry.in_flight = false;
                entry.watch = Default::default();
                entry.state = LoadState::Unavailable(message);
                true
            }
        }
    }

    /// The entry a worker result belongs to, provided it still describes the
    /// same session: a result for a superseded session is discarded.
    fn live_entry(
        &mut self,
        pane_id: NodeId,
        request: &StatsRequest,
        generation: u64,
    ) -> Option<&mut StatsEntry> {
        self.entries
            .get_mut(&pane_id)
            .filter(|entry| entry.request == *request && entry.generation == generation)
    }
}

/// Streams Claude sub-agent transcripts without retaining the whole directory
/// tree or every transcript path at once.
pub(crate) struct ClaudeSubagentFiles {
    pending: Vec<(PathBuf, std::fs::ReadDir)>,
    /// Watcher tokens for the session directory name and every directory
    /// listed, each taken before its listing, when a watched walk was asked.
    watch: Option<crate::transcript_watch::WatchStamp>,
}

/// A deeper sub-agent tree is not covered by the watcher (its stamp gives
/// up), so its statistics keep refreshing on their timer.
const MAX_WATCHED_SUBAGENT_DIRECTORIES: usize = 64;

impl ClaudeSubagentFiles {
    pub(crate) fn new(main_transcript: &std::path::Path) -> Result<Self, String> {
        Self::open(main_transcript, None)
    }

    /// Like [`Self::new`], extending `watch` with every directory it lists so
    /// a later sub-agent write, creation or removal shows as a change.
    pub(crate) fn new_watched(
        main_transcript: &std::path::Path,
        watch: crate::transcript_watch::WatchStamp,
    ) -> Result<Self, String> {
        Self::open(main_transcript, Some(watch))
    }

    /// The tokens a watched walk collected (empty for an unwatched one).
    pub(crate) fn into_watch(self) -> crate::transcript_watch::WatchStamp {
        self.watch.unwrap_or_default()
    }

    fn open(
        main_transcript: &std::path::Path,
        mut watch: Option<crate::transcript_watch::WatchStamp>,
    ) -> Result<Self, String> {
        let session = main_transcript.with_extension("");
        let directory = session.join("subagents");
        if let Some(watch) = watch.as_mut() {
            // Creating the session or sub-agent directory later is a change.
            watch.file(&session);
            if session.is_dir() {
                watch.file(&directory);
            }
            if directory.is_dir() {
                watch.directory(&directory);
            }
        }
        let pending = match std::fs::read_dir(&directory) {
            Ok(children) => vec![(directory.clone(), children)],
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(format!(
                    "Could not open sub-agent transcript directory {}: {error}; statistics incomplete",
                    directory.display()
                ));
            }
        };
        Ok(Self { pending, watch })
    }
}

impl Iterator for ClaudeSubagentFiles {
    type Item = Result<PathBuf, String>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let entry = match self.pending.last_mut() {
                Some((directory, children)) => match children.next() {
                    Some(Ok(entry)) => entry,
                    Some(Err(error)) => {
                        return Some(Err(format!(
                            "Could not read sub-agent transcript directory {}: {error}; statistics incomplete",
                            directory.display()
                        )));
                    }
                    None => {
                        self.pending.pop();
                        continue;
                    }
                },
                None => return None,
            };
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    return Some(Err(format!(
                        "Could not inspect sub-agent transcript path {}: {error}; statistics incomplete",
                        path.display()
                    )));
                }
            };
            if kind.is_dir() {
                if let Some(watch) = self.watch.as_mut() {
                    if watch.token_count() >= MAX_WATCHED_SUBAGENT_DIRECTORIES {
                        watch.invalidate();
                    } else {
                        watch.directory(&path);
                    }
                }
                match std::fs::read_dir(&path) {
                    Ok(children) => self.pending.push((path.clone(), children)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Some(Err(format!(
                            "Could not open sub-agent transcript directory {}: {error}; statistics incomplete",
                            path.display()
                        )));
                    }
                }
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
            {
                return Some(Ok(path));
            }
        }
    }
}

fn run_pass(pass: StatsPass, context: JobContext) -> Result<StatsEvent, String> {
    let StatsPass {
        pane_id,
        request,
        generation,
        known_path,
        accumulator,
        progress,
        storage,
        storage_quota,
        mut watch,
    } = pass;
    let (locator, verified_hint) = source::locator(&request)?;
    // A validated saved path avoids repeating potentially expensive discovery.
    // The additional admission covers the bounded decoder and temporary data.
    let restore_hold = if accumulator.is_none() {
        storage_quota
            .reserve_external_storage(128 * 1024 * 1024)
            .ok()
    } else {
        None
    };
    let restored = restore_hold
        .as_ref()
        .and_then(|_| persistent_cache::load(&request))
        .filter(|(path, saved)| {
            saved.retained_bytes() <= 16 * 1024 * 1024
                && known_path.as_ref().is_none_or(|known| known == path)
        });
    let (restored_path, restored_accumulator) = match restored {
        Some((path, saved)) => (Some(path), Some(saved)),
        None => (None, None),
    };
    let path = verified_hint.or(known_path).or(restored_path).or_else(|| {
        locator
            .transcript_for_session(&request.class, &request.session_id)
            .map(|transcript| transcript.path)
    });
    if locator.read_limit_reached() {
        if let Some(failure) = locator.read_limit_failure() {
            return Err(format!(
                "Statistics transcript discovery stopped: {failure}; this session remains unverified."
            ));
        }
        return Err(
            "Statistics transcript discovery could not finish because metadata processing was cancelled or failed; this session remains unverified."
                .into(),
        );
    }
    let Some(path) = path else {
        return Err("No verified transcript file for this session yet.".into());
    };
    if path.capacity() > 64 * 1024 {
        let limit = 64 * 1024;
        let observed = path.capacity();
        return Err(format!(
            "Statistics transcript path capacity limit reached: path uses {observed} bytes, limit {limit}, {} over; statistics incomplete.",
            observed.saturating_sub(limit)
        ));
    }
    // Watch before reading. Codex child rollouts can appear in any later day
    // directory, which the watcher does not cover: Codex keeps its timer.
    if request.class == AgentClass::Claude {
        watch.file(&path);
    } else {
        watch.invalidate();
    }
    let was_restored = restored_accumulator.is_some();
    let source_identity = persistent_cache::source_identity(&path).ok();
    let mut accumulator = accumulator
        .or(restored_accumulator)
        .unwrap_or_else(|| Box::new(StatsAccumulator::new(request.class.clone())));
    accumulator.attach_retention(storage);
    drop(restore_hold);
    if was_restored && !context.stop_requested() {
        if let Ok(hold) = storage_quota.reserve_external_storage(16 * 1024 * 1024) {
            if let Ok(mut slot) = progress.try_lock() {
                let mut stats = accumulator.snapshot();
                if stats.retained_bytes() <= 15 * 1024 * 1024 {
                    stats.retention = crate::session_stats::StatsRetention::new(Arc::new(hold));
                    *slot = Some(StatsEvent::Progress {
                        pane_id,
                        request: request.clone(),
                        generation,
                        stats,
                        done: accumulator.offset(),
                        total: std::fs::metadata(&path)
                            .map_or(accumulator.offset(), |metadata| metadata.len()),
                    });
                }
            }
        }
    }
    accumulator
        .ingest_file_cancellable(
            &path,
            || context.stop_requested(),
            |partial, done, total| {
                if done >= total {
                    return;
                }
                let quota = &storage_quota;
                let Ok(peak) = quota.reserve_external_storage(16 * 1024 * 1024) else {
                    return;
                };
                let Ok(mut slot) = progress.try_lock() else {
                    return;
                };
                let mut stats = partial.snapshot();
                let bytes = stats.retained_bytes().saturating_add(1024 * 1024);
                if bytes > 16 * 1024 * 1024 {
                    return;
                }
                let hold = quota.reserve_external_storage(bytes).unwrap_or(peak);
                stats.retention = crate::session_stats::StatsRetention::new(Arc::new(hold));
                *slot = Some(StatsEvent::Progress {
                    pane_id,
                    request: request.clone(),
                    generation,
                    stats,
                    done,
                    total,
                });
            },
        )
        .map_err(|error| {
            format!(
                "Could not read {}: {error}; statistics incomplete",
                path.display()
            )
        })?;
    if request.class == AgentClass::Codex {
        for child in crate::session_stats_codex_children::children_of(&path) {
            if context.stop_requested() {
                return Err("Statistics cancelled; totals incomplete".into());
            }
            match accumulator.ingest_codex_child_to_end(&child, &|| context.stop_requested()) {
                Ok(()) => {}
                // A thread file removed since discovery adds nothing more.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "Could not read sub-agent thread {}: {error}; statistics incomplete",
                        child.display()
                    ));
                }
            }
        }
    }
    if request.class == AgentClass::Claude {
        let mut files = ClaudeSubagentFiles::new_watched(&path, std::mem::take(&mut watch))?;
        for extra in files.by_ref() {
            let extra = extra?;
            if context.stop_requested() {
                return Err("Statistics cancelled; totals incomplete".into());
            }
            accumulator
                .ingest_extra_file_to_end(&extra, &|| context.stop_requested())
                .map_err(|error| {
                    format!(
                        "Could not read subagent {}: {error}; statistics incomplete",
                        extra.display()
                    )
                })?;
        }
        watch = files.into_watch();
    }
    if context.stop_requested() {
        return Err("Statistics cancelled; totals incomplete".into());
    }
    if source_identity.is_some() && source_identity == persistent_cache::source_identity(&path).ok()
    {
        if let Ok(_hold) = storage_quota.reserve_external_storage(128 * 1024 * 1024) {
            let _ =
                persistent_cache::save(&request, &path, &accumulator, || context.stop_requested());
        }
    }
    let mut stats = accumulator.snapshot();
    // The admitted peak remains alive across snapshot allocation and every
    // attempted shrink. A refused shrink keeps the safe independent peak;
    // it never pins a finite job credit or introduces an uncharged gap.
    let bytes = accumulator
        .retained_bytes()
        .saturating_add(stats.retained_bytes())
        .saturating_add(1024 * 1024);
    if bytes > 32 * 1024 * 1024 {
        return Err(
            "Statistics final physical capacity exceeds admission; totals incomplete".into(),
        );
    }
    if let Ok(hold) = storage_quota.reserve_external_storage(bytes) {
        let retention = crate::session_stats::StatsRetention::new(Arc::new(hold));
        accumulator.attach_retention(retention.clone());
        stats.retention = retention;
    }
    Ok(StatsEvent::Finished {
        pane_id,
        request,
        generation,
        path,
        accumulator,
        stats,
        watch,
    })
}
impl Drop for SessionStatsStore {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These transcript/throttle fixtures own their tenant and IO bank;
    // unrelated parallel tests cannot consume their first-pass admission.
    fn isolated_stats_store() -> (ilium_execution::Execution, SessionStatsStore) {
        use ilium_execution::{
            ClientLimits, Execution, ExecutionConfig, LaneConfig, QuotaGroup, QuotaLimits,
        };
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 1,
            jobs: 16,
            service_jobs: 0,
            input_bytes: 384 * 1024 * 1024,
            result_bytes: 256 * 1024 * 1024,
            worker_threads: 1,
            worker_bytes: 2 * 1024 * 1024,
        });
        let bank = |threads| LaneConfig {
            threads,
            queue_slots: if threads == 0 { 0 } else { 4 },
            priority: None,
            resident_bytes_per_thread: if threads == 0 { 0 } else { 1024 * 1024 },
        };
        let owner = Execution::start(
            quota,
            ExecutionConfig {
                cpu: bank(0),
                io: bank(1),
                service: bank(0),
            },
        )
        .unwrap();
        let client = owner
            .client(ClientLimits {
                jobs: 16,
                service_jobs: 0,
                input_bytes: 384 * 1024 * 1024,
                result_bytes: 256 * 1024 * 1024,
            })
            .unwrap();
        let mut store = SessionStatsStore::default();
        store.configure_execution(client);
        (owner, store)
    }

    /// Providers name their transcript directory after the project's canonical
    /// path (macOS `/var` -> `/private/var`, Windows 8.3 short names), which is
    /// also the form the transcript locator searches for.
    fn canonical_project(project: &std::path::Path) -> std::path::PathBuf {
        ilium_platform::paths::canonicalize(project).unwrap_or_else(|_| project.to_path_buf())
    }

    fn write_claude_transcript(home: &std::path::Path, project: &std::path::Path, id: &str) {
        let project = canonical_project(project);
        let project = project.as_path();
        let slug: String = project
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let directory = home.join(".claude").join("projects").join(slug);
        std::fs::create_dir_all(&directory).unwrap();
        let lines = [
            serde_json::json!({
                "type": "user", "sessionId": id, "cwd": project,
                "timestamp": "2026-09-25T10:00:00.000Z",
                "message": {"content": "hello there"}
            }),
            serde_json::json!({
                "type": "assistant", "sessionId": id, "cwd": project,
                "timestamp": "2026-09-25T10:00:05.000Z",
                "message": {"id": "msg_1", "model": "claude-sonnet-5", "content": [],
                    "usage": {"input_tokens": 3, "output_tokens": 9,
                        "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0}}
            }),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(directory.join(format!("{id}.jsonl")), body).unwrap();
    }

    fn write_codex_transcript(home: &std::path::Path, project: &std::path::Path, id: &str) {
        let project = canonical_project(project);
        let directory = home.join(".codex").join("sessions").join("2026/10/07");
        std::fs::create_dir_all(&directory).unwrap();
        let metadata = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": id, "cwd": project}
        });
        std::fs::write(
            directory.join(format!("rollout-2026-10-07T10-00-00-{id}.jsonl")),
            format!("{metadata}\n"),
        )
        .unwrap();
    }

    fn wait_for(store: &mut SessionStatsStore, pane_id: NodeId) {
        for _ in 0..200 {
            store.drain_events();
            if store
                .entry(pane_id)
                .is_some_and(|entry| entry.state != LoadState::Idle)
                && store
                    .entry(pane_id)
                    .is_some_and(|entry| !matches!(entry.state, LoadState::Loading { .. }))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("worker did not finish");
    }

    #[test]
    fn weekly_usage_interactive_refresh_progresses_beyond_the_cache_capacity() {
        let (_owner, mut store) = isolated_stats_store();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let request = |number| StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: format!("00000000-0000-4000-8000-{number:012x}"),
            project_path: project.path().to_path_buf(),
            home: home.path().to_path_buf(),
        };
        for number in 0..20 {
            let request = request(number);
            write_claude_transcript(home.path(), project.path(), &request.session_id);
            let pane_id = NodeId(6000 + number);
            assert!(store.request_refresh_interactive(pane_id, request, Instant::now()));
            wait_for(&mut store, pane_id);
            let entry = store.entry(pane_id).unwrap();
            assert_eq!(entry.state, LoadState::Ready);
            assert_eq!(entry.stats.as_ref().unwrap().tokens.output, 9);
        }
        assert_eq!(store.entries.len(), MAX_STATS_ENTRIES);
        assert!(store.entry(NodeId(6000)).is_none());

        assert!(store.request_refresh_interactive(NodeId(6000), request(0), Instant::now()));
        wait_for(&mut store, NodeId(6000));
        assert_eq!(store.entry(NodeId(6000)).unwrap().state, LoadState::Ready);
        assert_eq!(store.entries.len(), MAX_STATS_ENTRIES);
    }

    #[test]
    fn twelve_installed_statistics_release_the_single_finite_job_slot() {
        use ilium_execution::{
            ClientLimits, Execution, ExecutionConfig, LaneConfig, QuotaGroup, QuotaLimits,
            ShutdownMode,
        };
        let mib = 1024 * 1024;
        // Persistent sources are isolated only for this resource forcing test;
        // production always shares execution::process_quota(). The 64MiB
        // physical budget covers one admitted32MiB peak plus installed sources.
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 1,
            jobs: 1,
            service_jobs: 0,
            input_bytes: 128 * mib,
            result_bytes: mib,
            worker_threads: 1,
            worker_bytes: 64 * mib,
        });
        let lane = |threads| LaneConfig {
            threads,
            queue_slots: if threads == 0 { 0 } else { 1 },
            priority: None,
            resident_bytes_per_thread: if threads == 0 { 0 } else { mib },
        };
        let mut owner = Execution::start(
            quota.clone(),
            ExecutionConfig {
                cpu: lane(0),
                io: lane(1),
                service: lane(0),
            },
        )
        .unwrap();
        let client = owner
            .client(ClientLimits {
                jobs: 1,
                service_jobs: 0,
                input_bytes: 128 * mib,
                result_bytes: mib,
            })
            .unwrap();
        let mut store = SessionStatsStore::default();
        store.configure_execution(client);
        store.storage_quota = quota.clone();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        for number in 0..12 {
            // Discovery verifies provider UUIDs, including for synthetic fixtures.
            let session = format!("00000000-0000-4000-8000-{number:012x}");
            write_claude_transcript(home.path(), project.path(), &session);
            let pane = NodeId(3000 + number);
            assert!(store.request_refresh(
                pane,
                StatsRequest {
                    transcript_hint: None,
                    class: AgentClass::Claude,
                    session_id: session,
                    project_path: project.path().to_path_buf(),
                    home: home.path().to_path_buf()
                },
                Instant::now()
            ));
            wait_for(&mut store, pane);
            let entry = store.entry(pane).unwrap();
            assert_eq!(entry.state, LoadState::Ready);
            let stats = entry.stats.as_ref().unwrap();
            assert_eq!(stats.prompt_count, 1);
            assert_eq!(stats.tokens.output, 9);
            assert_eq!(
                quota.snapshot().jobs,
                0,
                "installed cache must not pin the single job credit"
            );
            assert_eq!(quota.snapshot().input_bytes, 0);
            assert_eq!(quota.snapshot().result_bytes, 0);
        }
        let exported = Arc::clone(store.entry(NodeId(3000)).unwrap().stats.as_ref().unwrap());
        assert_eq!(store.entries.len(), 12);
        drop(store);
        owner.request_shutdown(ShutdownMode::Cancel);
        assert_eq!(
            owner
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0
        );
        drop(owner);
        assert_eq!(quota.snapshot().jobs, 0);
        assert_eq!(quota.snapshot().worker_threads, 0);
        assert!(
            quota.snapshot().worker_bytes > 0,
            "exported immutable source survives its producer"
        );
        drop(exported);
        assert_eq!(quota.snapshot().worker_bytes, 0);
    }

    #[test]
    fn queued_cancelled_pass_keeps_its_slot_until_real_worker_receipt() {
        use ilium_execution::{
            ClientLimits, Execution, ExecutionConfig, LaneConfig, QuotaGroup, QuotaLimits,
            ShutdownMode,
        };
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 1,
            jobs: 16,
            service_jobs: 0,
            input_bytes: 512 * 1024 * 1024,
            result_bytes: 256 * 1024 * 1024,
            worker_threads: 1,
            // Resident IO storage plus shared bank/queue metadata.
            worker_bytes: 2 * 1024 * 1024,
        });
        let bank = |threads| LaneConfig {
            threads,
            queue_slots: if threads == 0 { 0 } else { 4 },
            priority: None,
            resident_bytes_per_thread: if threads == 0 { 0 } else { 1024 * 1024 },
        };
        let mut owner = Execution::start(
            quota,
            ExecutionConfig {
                cpu: bank(0),
                io: bank(1),
                service: bank(0),
            },
        )
        .unwrap();
        let client = owner
            .client(ClientLimits {
                jobs: 16,
                service_jobs: 0,
                input_bytes: 384 * 1024 * 1024,
                result_bytes: 256 * 1024 * 1024,
            })
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let mut blocked = client
            .try_submit(
                Lane::Io,
                JobCost {
                    input_bytes: 1024 * 1024,
                    result_bytes: 1024 * 1024,
                },
                move |_: JobContext| -> Result<(), String> {
                    started_tx.send(std::thread::current().id()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                },
            )
            .unwrap();
        assert_ne!(
            started_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            std::thread::current().id()
        );
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut store = SessionStatsStore::default();
        store.configure_execution(client.clone());
        let started = Instant::now();
        assert!(store.request_refresh(
            NodeId(88),
            StatsRequest {
                transcript_hint: None,
                class: AgentClass::Codex,
                session_id: "synthetic-session".into(),
                project_path: project.path().to_path_buf(),
                home: home.path().to_path_buf()
            },
            started
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(store.in_flight_count(), 1);
        assert!(store.reconcile_contexts(&HashMap::new()));
        assert_eq!(
            store.in_flight_count(),
            1,
            "cancel request cannot pretend the IO owner already retired"
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.in_flight_count() != 0 {
            store.drain_events();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(store.entry(NodeId(88)).is_none());
        loop {
            match blocked.try_take() {
                JobPoll::Pending => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
                JobPoll::Ready(result) => {
                    drop(result);
                    break;
                }
                _ => panic!("blocker receipt lost"),
            }
        }
        drop(store);
        drop(client);
        owner.request_shutdown(ShutdownMode::Drain);
        assert_eq!(
            owner
                .join_until_background(Instant::now() + Duration::from_secs(3))
                .unwrap()
                .remaining_workers,
            0
        );
    }

    #[test]
    fn a_pass_reads_the_transcript_and_a_second_pass_is_throttled() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        // The locator slugs the platform-canonical form; `std`'s Windows
        // `\\?\` spelling would land the fixture in a different directory.
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let id = "11111111-1111-4111-8111-111111111111";
        write_claude_transcript(home.path(), &project_path, id);

        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: id.to_string(),
            project_path,
            home: home.path().to_path_buf(),
        };
        let (mut owner, mut store) = isolated_stats_store();
        let pane_id = NodeId(7);
        let started = Instant::now();
        assert!(store.request_refresh(pane_id, request.clone(), started));
        wait_for(&mut store, pane_id);

        let entry = store.entry(pane_id).unwrap();
        assert_eq!(entry.state, LoadState::Ready);
        let stats = entry.stats.as_ref().unwrap();
        assert_eq!(stats.prompt_count, 1);
        assert_eq!(stats.tokens.output, 9);

        assert!(
            !store.request_refresh(pane_id, request.clone(), started + Duration::from_secs(1)),
            "a refresh inside the interval is skipped"
        );
        assert!(store.request_refresh(pane_id, request, started + REFRESH_INTERVAL));
        let refreshing = store.entry(pane_id).unwrap();
        assert!(refreshing.in_flight);
        assert_eq!(
            refreshing.stats.as_ref().unwrap().prompt_count,
            1,
            "the last snapshot remains available while the refresh is pending"
        );
        wait_for(&mut store, pane_id);
        assert_eq!(store.entry(pane_id).unwrap().state, LoadState::Ready);
        drop(store);
        owner.request_shutdown(ilium_execution::ShutdownMode::Drain);
        assert_eq!(
            owner
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0,
            "isolated statistics IO worker joined"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn watched_claude_statistics_skip_background_passes_until_the_transcript_changes() {
        use ilium_platform::file_watch::{FileWatchConfig, FileWatcher};
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let id = "77777777-7777-4777-8777-777777777777";
        write_claude_transcript(home.path(), &project_path, id);
        let watcher = FileWatcher::start(FileWatchConfig {
            coalesce: Duration::from_millis(5),
            ..FileWatchConfig::default()
        })
        .unwrap();
        let changes = watcher.handle().subscribe();
        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: id.to_string(),
            project_path,
            home: home.path().to_path_buf(),
        };
        let (_owner, mut store) = isolated_stats_store();
        store.watch_for_test = Some(watcher.handle());
        let pane_id = NodeId(17);
        // `wait_for` returns at once for an entry that already has stats.
        let settle = |store: &mut SessionStatsStore| {
            for _ in 0..500 {
                store.drain_events();
                if store.entry(pane_id).is_some_and(|entry| !entry.in_flight) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("statistics pass did not finish");
        };
        let started = Instant::now();
        assert!(store.request_refresh(pane_id, request.clone(), started));
        wait_for(&mut store, pane_id);
        assert_eq!(store.entry(pane_id).unwrap().state, LoadState::Ready);
        let transcript = store
            .entry(pane_id)
            .unwrap()
            .transcript_path
            .clone()
            .unwrap();

        assert!(
            !store.request_refresh(pane_id, request.clone(), started + REFRESH_INTERVAL),
            "nothing was written, so the background pass is skipped"
        );
        assert!(
            store.request_refresh_interactive(pane_id, request.clone(), started + REFRESH_INTERVAL),
            "an interactive refresh still runs"
        );
        settle(&mut store);

        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while changes
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("transcript change")
            .path
            != transcript
        {}
        assert!(store.request_refresh(pane_id, request, started + REFRESH_INTERVAL * 2));
        settle(&mut store);
        assert_eq!(store.entry(pane_id).unwrap().state, LoadState::Ready);
    }

    #[test]
    fn codex_session_lookup_succeeds_after_more_than_4096_unrelated_files() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let session = "123e4567-e89b-12d3-a456-426614174000";
        write_codex_transcript(home.path(), project.path(), session);
        let directory = home
            .path()
            .join(".codex")
            .join("sessions")
            .join("2026/10/07");
        for index in 0..4_200 {
            std::fs::write(directory.join(format!("unrelated-{index}.jsonl")), "").unwrap();
        }

        let (mut owner, mut store) = isolated_stats_store();
        let pane_id = NodeId(9);
        assert!(store.request_refresh(
            pane_id,
            StatsRequest {
                transcript_hint: None,
                class: AgentClass::Codex,
                session_id: session.into(),
                project_path: project.path().to_path_buf(),
                home: home.path().to_path_buf(),
            },
            Instant::now(),
        ));
        wait_for(&mut store, pane_id);
        assert_eq!(store.entry(pane_id).unwrap().state, LoadState::Ready);
        drop(store);
        owner.request_shutdown(ilium_execution::ShutdownMode::Drain);
        assert_eq!(
            owner
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0,
            "isolated statistics IO worker joined"
        );
    }

    #[test]
    fn claude_subagent_files_count_toward_the_session_and_are_read_incrementally() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let id = "33333333-3333-4333-8333-333333333333";
        write_claude_transcript(home.path(), &project_path, id);
        let main_transcript = TranscriptLocator::new(home.path(), &project_path)
            .transcript_for_session(&AgentClass::Claude, id)
            .unwrap()
            .path;
        // Workflow runs nest their agents one folder deeper.
        let nested = main_transcript
            .with_extension("")
            .join("subagents")
            .join("workflows")
            .join("wf_1");
        std::fs::create_dir_all(&nested).unwrap();
        let side_call = |message_id: &str, output: u64| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "assistant", "sessionId": id, "isSidechain": true,
                    "timestamp": "2026-09-25T10:01:00.000Z",
                    "message": {"id": message_id, "model": "claude-sonnet-5", "content": [],
                        "usage": {"input_tokens": 1, "output_tokens": output,
                            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}
                })
            )
        };
        let agent_file = nested.join("agent-a1.jsonl");
        std::fs::write(&agent_file, side_call("msg_side_1", 1000)).unwrap();

        let files = ClaudeSubagentFiles::new(&main_transcript)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files, vec![agent_file.clone()]);

        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: id.to_string(),
            project_path,
            home: home.path().to_path_buf(),
        };
        let (mut owner, mut store) = isolated_stats_store();
        let pane_id = NodeId(9);
        let started = Instant::now();
        store.request_refresh(pane_id, request.clone(), started);
        wait_for(&mut store, pane_id);
        let stats = store.entry(pane_id).unwrap().stats.clone().unwrap();
        assert_eq!(
            stats.tokens.output,
            9 + 1000,
            "main file plus the sub-agent"
        );

        // A second pass reads only what the sub-agent file gained, and never
        // counts the same message id twice.
        let mut grown = std::fs::read_to_string(&agent_file).unwrap();
        grown.push_str(&side_call("msg_side_1", 1000));
        grown.push_str(&side_call("msg_side_2", 500));
        std::fs::write(&agent_file, grown).unwrap();
        assert!(store.request_refresh(pane_id, request, started + REFRESH_INTERVAL));
        // The entry is already Ready from the first pass, so wait for the
        // second pass's result itself rather than for a state change.
        for _ in 0..250 {
            store.drain_events();
            let output = store
                .entry(pane_id)
                .unwrap()
                .stats
                .as_ref()
                .unwrap()
                .tokens
                .output;
            if output != 9 + 1000 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let stats = store.entry(pane_id).unwrap().stats.clone().unwrap();
        assert_eq!(stats.tokens.output, 9 + 1000 + 500);
        drop(store);
        owner.request_shutdown(ilium_execution::ShutdownMode::Drain);
        assert_eq!(
            owner
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0,
            "isolated statistics IO worker joined"
        );
    }

    #[test]
    fn claude_subagent_inventory_streams_more_than_4096_transcripts() {
        let home = tempfile::tempdir().unwrap();
        let main_transcript = home.path().join("session.jsonl");
        let directory = main_transcript.with_extension("").join("subagents");
        std::fs::create_dir_all(&directory).unwrap();
        for index in 0..4_200 {
            std::fs::write(directory.join(format!("agent-{index}.jsonl")), "").unwrap();
        }

        let mut seen = 0;
        for path in ClaudeSubagentFiles::new(&main_transcript).unwrap() {
            assert!(path.is_ok());
            seen += 1;
        }
        assert_eq!(seen, 4_200);
    }

    #[test]
    fn claude_subagent_offsets_use_the_memory_budget_not_a_4096_file_cutoff() {
        let directory = tempfile::tempdir().unwrap();
        let mut accumulator = StatsAccumulator::new(AgentClass::Claude);
        for index in 0..4_200 {
            let path = directory.path().join(format!("agent-{index}.jsonl"));
            std::fs::write(&path, "{}\n").unwrap();
            accumulator.ingest_extra_file(&path).unwrap();
        }

        assert!(accumulator.retained_bytes() < 8 * 1024 * 1024);
    }

    #[test]
    fn a_missing_transcript_reports_unavailable() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: "22222222-2222-4222-8222-222222222222".to_string(),
            project_path: project.path().to_path_buf(),
            home: home.path().to_path_buf(),
        };
        let mut store = SessionStatsStore::default();
        let pane_id = NodeId(3);
        store.request_refresh(pane_id, request, Instant::now());
        wait_for(&mut store, pane_id);
        assert!(matches!(
            store.entry(pane_id).unwrap().state,
            LoadState::Unavailable(_)
        ));
    }
}

#[cfg(test)]
mod independent_identity_tests {
    use super::*;
    fn request() -> StatsRequest {
        StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: "same-id".into(),
            project_path: PathBuf::from("/fixture/old-project"),
            home: PathBuf::from("/fixture/old-home"),
        }
    }
    fn seed(
        store: &mut SessionStatsStore,
        pane_id: NodeId,
        request: StatsRequest,
        generation: u64,
    ) -> Arc<SessionStats> {
        let stats = Arc::new(SessionStats {
            prompt_count: 991,
            ..SessionStats::default()
        });
        store.insert_ready_for_test(pane_id, stats.clone());
        let entry = store.entries.get_mut(&pane_id).unwrap();
        entry.request = request;
        entry.generation = generation;
        entry.in_flight = true;
        entry.transcript_path = Some(PathBuf::from("/fixture/old.jsonl"));
        stats
    }
    #[test]
    fn same_session_string_in_another_owner_must_not_reuse_prior_stats() {
        for changed_field in 0..3 {
            let mut store = SessionStatsStore::default();
            let pane_id = NodeId(700);
            let original = request();
            seed(&mut store, pane_id, original.clone(), 0);
            let mut replacement = original.clone();
            match changed_field {
                0 => replacement.class = AgentClass::Codex,
                1 => replacement.project_path = PathBuf::from("/fixture/new-project"),
                _ => replacement.home = PathBuf::from("/fixture/new-home"),
            }
            assert!(store.matching_entry(pane_id, &replacement).is_none());
            assert!(store.request_refresh(pane_id, replacement, Instant::now()));
            assert!(
                store.entry(pane_id).unwrap().stats.is_none(),
                "old owner snapshot must be hidden immediately"
            );
            assert!(store.entry(pane_id).unwrap().transcript_path.is_none());
        }
    }
    #[test]
    fn unresolved_replacement_drops_inflight_cache_and_all_late_result_kinds() {
        let mut store = SessionStatsStore::default();
        let pane_id = NodeId(701);
        let original = request();
        seed(&mut store, pane_id, original.clone(), 11);
        assert!(store.reconcile_contexts(&HashMap::new()));
        let events = [
            StatsEvent::Progress {
                pane_id,
                request: original.clone(),
                generation: 11,
                stats: SessionStats::default(),
                done: 1,
                total: 2,
            },
            StatsEvent::Failed {
                pane_id,
                request: original.clone(),
                generation: 11,
                message: "old".into(),
            },
            StatsEvent::Finished {
                pane_id,
                request: original,
                generation: 11,
                path: PathBuf::from("old"),
                accumulator: Box::new(StatsAccumulator::new(AgentClass::Claude)),
                stats: SessionStats::default(),
                watch: Default::default(),
            },
        ];
        for event in events {
            store.events_tx.send(event).unwrap();
        }
        assert!(!store.drain_events());
        assert!(store.entry(pane_id).is_none());
    }
    #[test]
    fn same_historical_transcript_keeps_exact_cached_snapshot() {
        let mut store = SessionStatsStore::default();
        let pane_id = NodeId(702);
        let original = request();
        let stats = seed(&mut store, pane_id, original.clone(), 12);
        assert!(!store.reconcile_contexts(&HashMap::from([(pane_id, original.clone())])));
        assert!(Arc::ptr_eq(
            &stats,
            store
                .matching_entry(pane_id, &original)
                .unwrap()
                .stats
                .as_ref()
                .unwrap()
        ));
    }
    #[test]
    fn returning_to_same_identity_rejects_worker_from_earlier_generation() {
        let mut store = SessionStatsStore::default();
        let pane_id = NodeId(703);
        let original = request();
        seed(&mut store, pane_id, original.clone(), 31);
        store.reconcile_contexts(&HashMap::new());
        let stats = seed(&mut store, pane_id, original.clone(), 32);
        assert!(!store.apply(StatsEvent::Progress {
            pane_id,
            request: original.clone(),
            generation: 31,
            stats: SessionStats::default(),
            done: 1,
            total: 2
        }));
        assert!(!store.apply(StatsEvent::Failed {
            pane_id,
            request: original.clone(),
            generation: 31,
            message: "old".into()
        }));
        assert!(!store.apply(StatsEvent::Finished {
            pane_id,
            request: original,
            generation: 31,
            path: PathBuf::from("old"),
            accumulator: Box::new(StatsAccumulator::new(AgentClass::Claude)),
            stats: SessionStats::default(),
            watch: Default::default(),
        }));
        assert!(Arc::ptr_eq(
            &stats,
            store.entry(pane_id).unwrap().stats.as_ref().unwrap()
        ));
    }
}

#[cfg(test)]
mod cache_pressure_tests {
    use super::*;

    fn full_store() -> SessionStatsStore {
        let mut store = SessionStatsStore::default();
        for pane in 1..=16 {
            store.insert_ready_for_test(NodeId(pane), Arc::new(SessionStats::default()));
        }
        store
    }

    fn defer_background(store: &mut SessionStatsStore) {
        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Codex,
            session_id: "synthetic-cache-pressure".into(),
            project_path: PathBuf::from("/fixture/project"),
            home: PathBuf::from("/fixture/home"),
        };
        assert!(!store.request_refresh(NodeId(8181), request, Instant::now()));
        assert_eq!(store.entries.len(), 16);
        assert!(store.entries.values().all(|entry| entry.stats.is_some()));
    }

    #[test]
    fn cache_pressure_identifies_background_pane_without_discarding_cached_totals() {
        let mut store = full_store();
        defer_background(&mut store);
        let diagnostic = store.diagnostic().unwrap();
        assert!(diagnostic.contains("background"));
        assert!(diagnostic.contains("8181"));
        assert!(diagnostic.contains("16/16"));
        assert!(diagnostic.contains("0/3"));
    }

    #[test]
    fn cache_pressure_disappears_after_any_supported_slot_release() {
        for release in 0..3 {
            let mut store = full_store();
            defer_background(&mut store);
            assert!(store.diagnostic().is_some());
            match release {
                0 => store.forget(NodeId(1)),
                1 => store.retain_panes(|pane| pane != NodeId(1)),
                _ => {
                    store.reconcile_contexts(&HashMap::new());
                }
            }
            assert!(
                store.diagnostic().is_none(),
                "resolved pressure must not stay in F9"
            );
        }
    }

    #[test]
    fn cache_pressure_does_not_resurface_after_release_and_unrelated_refill() {
        for release in 0..3 {
            let mut store = full_store();
            defer_background(&mut store);
            match release {
                0 => store.forget(NodeId(1)),
                1 => store.retain_panes(|pane| pane != NodeId(1)),
                _ => {
                    let contexts = store
                        .entries
                        .iter()
                        .filter(|(pane, _)| **pane != NodeId(1))
                        .map(|(pane, entry)| (*pane, entry.request.clone()))
                        .collect();
                    store.reconcile_contexts(&contexts);
                }
            }
            store.insert_ready_for_test(NodeId(9000), Arc::new(SessionStats::default()));
            assert_eq!(store.entries.len(), 16);
            assert!(
                store.diagnostic().is_none(),
                "old refusal must not revive on refill"
            );
        }
    }

    #[test]
    fn cache_pressure_disappears_when_requested_pane_has_a_slot() {
        let mut store = full_store();
        defer_background(&mut store);
        store.forget(NodeId(1));
        store.insert_ready_for_test(NodeId(8181), Arc::new(SessionStats::default()));
        assert_eq!(store.entries.len(), 16);
        assert!(store.diagnostic().is_none());
    }
}
