//! Bounded latest-recorded-model cache for agent tree icons.
//! Uses the existing execution client; no thread or independent quota.
use crate::session_stats_store::StatsRequest;
use ilium_agent_session::{TranscriptLocator, TranscriptReadLimits};
use ilium_core::{AgentClass, NodeId};
use ilium_execution::{
    Client, Job, JobContext, JobCost, JobOutcome, JobPoll, Lane, Receipt, StorageAdmission,
};
use serde::Deserialize;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{File, Metadata},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};

const WINDOW: usize = 1024 * 1024;
const REFRESH: Duration = Duration::from_secs(3);
/// A hidden Claude pane whose model inputs are unchanged is re-checked this
/// many refresh periods later; a displayed pane keeps the base period.
const HIDDEN_UNCHANGED_FACTOR: u32 = 3;
const CODEX_SCREEN_REFRESH: Duration = Duration::from_secs(1);
const MAX_PATH: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}
impl Stamp {
    fn read(meta: &Metadata) -> Self {
        Self {
            length: meta.len(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            },
        }
    }
    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.identity == other.identity
        }
        #[cfg(not(unix))]
        {
            self.created.is_some() && self.created == other.created
        }
    }
    fn can_extend(&self, previous: &Self) -> bool {
        self.same_file(previous)
            && self.length >= previous.length
            && (self.length != previous.length || self.modified == previous.modified)
    }
}
/// Metadata of the two files that decide a Claude pane's recorded model (the
/// bridge registry and the session's observation); `None` means absent.
type ClaudeStamps = [Option<Stamp>; 2];

#[derive(Clone, Debug)]
struct FileState {
    path: PathBuf,
    stamp: Stamp,
    complete_end: u64,
}
#[derive(Clone, Debug)]
struct Scan {
    file: FileState,
    end: u64,
    floor: u64,
    top: u64,
    reset: bool,
}
struct Entry {
    request: StatsRequest,
    generation: u64,
    model: Option<String>,
    model_is_statusline_observation: bool,
    diagnostic: Option<String>,
    file: Option<FileState>,
    scan: Option<Scan>,
    /// Claude only: input metadata at the last full verification; unchanged
    /// metadata means the recorded model cannot have changed.
    claude_stamps: Option<ClaudeStamps>,
    /// Shared-watcher tokens taken before the last complete read of this
    /// entry's inputs; while unchanged no read job is submitted at all.
    watch: crate::transcript_watch::WatchStamp,
    /// Canonical paths for this entry's request (one pane identity), so the
    /// periodic transcript checks do not resolve them again every time.
    canonical: Arc<ilium_agent_session::CanonicalPathMemo>,
    due: Instant,
    _storage: Arc<StorageAdmission>,
}
/// Live model contexts shared between the tick and every frame; valid while
/// the tree and agent identities still match (see `App::model_contexts`).
struct ContextMemo {
    epoch: u64,
    contexts: Arc<BTreeMap<NodeId, StatsRequest>>,
}
/// One Codex pane's screen at a scan: its text is copied only when the
/// displayed screen changed since the previous scan.
struct CodexScreen {
    request: StatsRequest,
    key: crate::terminal_view::ScreenScanKey,
    contents: Option<String>,
}
#[derive(Clone)]
struct Owner {
    pane: NodeId,
    request: StatsRequest,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct SessionModelCache {
    client: Option<Client>,
    entries: BTreeMap<NodeId, Entry>,
    codex_screen_models: BTreeMap<NodeId, (StatsRequest, String)>,
    codex_screen_keys: BTreeMap<NodeId, (StatsRequest, crate::terminal_view::ScreenScanKey)>,
    last_codex_screen_scan: Option<Instant>,
    pending: Option<Pending>,
    last_scheduled: Option<NodeId>,
    generation: u64,
    context_memo: RefCell<Option<ContextMemo>>,
    /// `(enabled, memo epoch)` last applied to the Claude status-line bridge.
    reconciled: Option<(bool, u64)>,
    /// Displayed panes: refreshed first and at the base rate.
    priority: BTreeSet<NodeId>,
    #[cfg(test)]
    jobs_submitted: u64,
    #[cfg(test)]
    unchanged_results: u64,
    /// Reads skipped because the shared watcher vouched for the inputs.
    #[cfg(test)]
    watch_skips: u64,
    #[cfg(test)]
    context_rebuilds: std::cell::Cell<u64>,
    #[cfg(test)]
    screen_copies: std::cell::Cell<u64>,
    #[cfg(test)]
    claude_config_dir_for_test: Option<PathBuf>,
    /// A private transcript watcher instead of the client-wide one.
    #[cfg(test)]
    watch_for_test: Option<ilium_platform::file_watch::FileWatchHandle>,
}
impl std::fmt::Debug for SessionModelCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionModelCache")
            .field("entries", &self.entries.len())
            .finish()
    }
}
enum Pending {
    Reading(Owner, Receipt<ReadWindow>),
    ParseReady(Owner, Box<ParseWindow>),
    Parsing(Owner, Receipt<ParseWindow>),
}
impl Pending {
    fn owner(&self) -> &Owner {
        match self {
            Self::Reading(owner, _) | Self::ParseReady(owner, _) | Self::Parsing(owner, _) => owner,
        }
    }
    fn cancel(&self) {
        match self {
            Self::Reading(_, receipt) => receipt.cancel(),
            Self::Parsing(_, receipt) => receipt.cancel(),
            Self::ParseReady(..) => {}
        }
    }
}
impl SessionModelCache {
    #[cfg(test)]
    fn configure_claude_config_dir_for_test(&mut self, config_dir: PathBuf) {
        self.claude_config_dir_for_test = Some(config_dir);
    }

    pub(crate) fn configure_execution(&mut self, client: Client) {
        self.client = Some(client);
    }
    pub(crate) fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel();
        }
    }
    pub(crate) fn invalidate_model_icons(&mut self) {
        self.cancel_pending();
        self.entries.clear();
        self.codex_screen_models.clear();
        self.codex_screen_keys.clear();
        self.last_codex_screen_scan = None;
        self.last_scheduled = None;
        self.reconciled = None;
    }
    pub(crate) fn set_priority(&mut self, panes: BTreeSet<NodeId>) {
        if self.priority != panes {
            self.priority = panes;
        }
    }
    pub(crate) fn model(&self, pane: NodeId, request: &StatsRequest) -> Option<&str> {
        self.entries
            .get(&pane)
            .filter(|entry| {
                entry.request == *request
                    && entry.scan.is_none()
                    && (request.class != AgentClass::Claude
                        || entry.model_is_statusline_observation)
            })?
            .model
            .as_deref()
    }
    #[cfg(test)]
    pub(crate) fn diagnostic(&self, pane: NodeId, request: &StatsRequest) -> Option<&str> {
        self.entries
            .get(&pane)
            .filter(|entry| entry.request == *request)?
            .diagnostic
            .as_deref()
    }

    /// Copying every Codex pane's screen text costs one allocation per pane,
    /// so callers check this before building the screens they would pass to
    /// `refresh_codex_screen_models`, not after.
    fn codex_screen_scan_is_due(&self, now: Instant) -> bool {
        self.last_codex_screen_scan
            .is_none_or(|last| now.saturating_duration_since(last) >= CODEX_SCREEN_REFRESH)
    }
    fn refresh_codex_screen_models(
        &mut self,
        screens: BTreeMap<NodeId, CodexScreen>,
        now: Instant,
    ) -> bool {
        if !self.codex_screen_scan_is_due(now) {
            return false;
        }
        self.last_codex_screen_scan = Some(now);
        let mut keys = BTreeMap::new();
        let mut next = BTreeMap::new();
        for (pane, screen) in screens {
            let model = match &screen.contents {
                Some(contents) => codex_status_line_model(contents),
                // Unchanged screen: the model read from it last time stands.
                None => self
                    .codex_screen_models
                    .get(&pane)
                    .filter(|(request, _)| *request == screen.request)
                    .map(|(_, model)| model.clone()),
            };
            if let Some(model) = model {
                next.insert(pane, (screen.request.clone(), model));
            }
            keys.insert(pane, (screen.request, screen.key));
        }
        self.codex_screen_keys = keys;
        if self.codex_screen_models == next {
            return false;
        }
        self.codex_screen_models = next;
        true
    }
    fn codex_screen_model(&self, pane: NodeId, request: &StatsRequest) -> Option<&str> {
        self.codex_screen_models
            .get(&pane)
            .filter(|(observed_request, _)| observed_request == request)
            .map(|(_, model)| model.as_str())
    }
    fn live(&self, owner: &Owner) -> bool {
        self.entries.get(&owner.pane).is_some_and(|entry| {
            entry.generation == owner.generation && entry.request == owner.request
        })
    }
    /// Call with only live supported panes; an empty map disables and clears.
    /// Context reconciliation precedes completion collection, fencing ABA changes.
    #[cfg(test)]
    pub(crate) fn tick(&mut self, contexts: BTreeMap<NodeId, StatsRequest>, now: Instant) -> bool {
        self.tick_with(&contexts, now)
    }
    fn tick_with(&mut self, contexts: &BTreeMap<NodeId, StatsRequest>, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|pane, entry| contexts.get(pane) == Some(&entry.request));
        let mut changed = before != self.entries.len();
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !self.live(pending.owner()))
        {
            self.cancel_pending();
        }
        for (pane, request) in contexts {
            let pane = *pane;
            if self.entries.contains_key(&pane) {
                continue;
            }
            let request = request.clone();
            // Charge retained paths, request and map entry before insertion.
            if request.session_id.len() > MAX_PATH
                || request.project_path.capacity() > MAX_PATH
                || request.home.capacity() > MAX_PATH
            {
                continue;
            }
            let bytes = request.session_id.capacity()
                + request.project_path.capacity()
                + request.home.capacity()
                + MAX_PATH * 2
                + 4096;
            let Ok(storage) = crate::execution::process_quota().reserve_external_storage(bytes)
            else {
                continue;
            };
            let Some(generation) = self.generation.checked_add(1) else {
                continue;
            };
            self.generation = generation;
            self.entries.insert(
                pane,
                Entry {
                    request,
                    generation,
                    model: None,
                    model_is_statusline_observation: false,
                    diagnostic: None,
                    file: None,
                    scan: None,
                    claude_stamps: None,
                    watch: Default::default(),
                    canonical: Arc::default(),
                    due: now,
                    _storage: Arc::new(storage),
                },
            );
        }
        changed |= self.collect(now);
        if self.pending.is_none() {
            self.schedule(now);
        }
        changed
    }
    fn schedule(&mut self, now: Instant) {
        let Some(client) = self.client.clone() else {
            return;
        };
        // Entries the shared watcher vouches for are pushed back without a
        // job; at most one pass over the entries per tick.
        let mut gated = 0;
        let pane = loop {
            // Round-robin among due entries, displayed panes first.
            let pick = |only_priority: bool| {
                let eligible = |(pane, entry): &(&NodeId, &Entry)| {
                    entry.due <= now && (!only_priority || self.priority.contains(*pane))
                };
                self.entries
                    .iter()
                    .filter(eligible)
                    .find(|(pane, _)| self.last_scheduled.is_none_or(|last| **pane > last))
                    .or_else(|| self.entries.iter().find(eligible))
                    .map(|(pane, _)| *pane)
            };
            let Some(pane) = pick(true).or_else(|| pick(false)) else {
                return;
            };
            self.last_scheduled = Some(pane);
            let displayed = self.priority.contains(&pane);
            let entry = self.entries.get_mut(&pane).expect("selected entry exists");
            entry.due = now + REFRESH;
            if !entry_unchanged_by_watch(entry) {
                break pane;
            }
            #[cfg(test)]
            {
                self.watch_skips += 1;
            }
            // Same back-off an `Unchanged` job result applies.
            if entry.request.class == AgentClass::Claude && !displayed {
                entry.due = now + REFRESH * HIDDEN_UNCHANGED_FACTOR;
            }
            gated += 1;
            if gated >= self.entries.len() {
                return;
            }
        };
        let entry = self.entries.get_mut(&pane).expect("selected entry exists");
        let Ok(storage) = crate::execution::process_quota().reserve_external_storage(2 * WINDOW)
        else {
            return;
        };
        let owner = Owner {
            pane,
            request: entry.request.clone(),
            generation: entry.generation,
        };
        let job = ReadWindow {
            request: entry.request.clone(),
            previous: entry.file.clone(),
            previous_claude_stamps: entry.claude_stamps.clone(),
            scan: entry.scan.clone(),
            canonical: Arc::clone(&entry.canonical),
            storage: Arc::new(storage),
            #[cfg(test)]
            claude_config_dir: self.claude_config_dir_for_test.clone(),
            #[cfg(test)]
            watch_for_test: self.watch_for_test.clone(),
        };
        match client.try_submit(
            Lane::Io,
            JobCost {
                input_bytes: 16 * WINDOW,
                result_bytes: 2 * WINDOW,
            },
            job,
        ) {
            Ok(receipt) => {
                #[cfg(test)]
                {
                    self.jobs_submitted += 1;
                }
                self.pending = Some(Pending::Reading(owner, receipt))
            }
            Err(_) => { /* due time and cursor retain fair, bounded retries */ }
        }
    }
    fn collect(&mut self, now: Instant) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        match pending {
            Pending::Reading(owner, mut receipt) => match receipt.try_take() {
                JobPoll::Pending => self.pending = Some(Pending::Reading(owner, receipt)),
                JobPoll::Lost | JobPoll::Taken => {
                    return self.fail(&owner, "Model read result unavailable".into(), now);
                }
                JobPoll::Ready(outcome) => {
                    let (outcome, hold) = outcome.into_parts();
                    match outcome {
                        JobOutcome::Finished(Ok(ReadResult::Unchanged { watch })) => {
                            #[cfg(test)]
                            {
                                self.unchanged_results += 1;
                            }
                            if self.live(&owner) {
                                if let Some(entry) = self.entries.get_mut(&owner.pane) {
                                    entry.watch = watch;
                                }
                            }
                            // A Claude pane whose bridge inputs did not move
                            // is polled again at the base rate only while
                            // displayed; hidden panes back off.
                            if owner.request.class == AgentClass::Claude
                                && !self.priority.contains(&owner.pane)
                            {
                                if let Some(entry) = self.entries.get_mut(&owner.pane) {
                                    entry.due = now + REFRESH * HIDDEN_UNCHANGED_FACTOR;
                                }
                            }
                        }
                        JobOutcome::Finished(Ok(ReadResult::RecordedModel {
                            model,
                            claude_stamps,
                            watch,
                        })) => {
                            let entry = self.entries.get_mut(&owner.pane).expect("live owner");
                            let changed = entry.model != model;
                            entry.model = model;
                            entry.model_is_statusline_observation = true;
                            entry.claude_stamps = claude_stamps;
                            entry.watch = watch;
                            entry.file = None;
                            entry.scan = None;
                            entry.diagnostic = None;
                            entry.due = now + REFRESH;
                            drop(hold);
                            return changed;
                        }
                        JobOutcome::Finished(Ok(ReadResult::Window(mut window))) => {
                            // The parse decides `file`; the token describes
                            // the read it parses (a failed parse clears it).
                            if self.live(&owner) {
                                if let Some(entry) = self.entries.get_mut(&owner.pane) {
                                    entry.watch = std::mem::take(&mut window.watch);
                                }
                            }
                            self.pending = Some(Pending::ParseReady(
                                owner,
                                Box::new(ParseWindow {
                                    class: window.class.clone(),
                                    window,
                                }),
                            ))
                        }
                        JobOutcome::Finished(Err(error)) => {
                            drop(hold);
                            return self.fail(&owner, error, now);
                        }
                        _ => {
                            drop(hold);
                            return self.fail(
                                &owner,
                                "Model observation cancelled or failed".into(),
                                now,
                            );
                        }
                    }
                    drop(hold);
                }
            },
            Pending::ParseReady(owner, job) => {
                let Some(client) = self.client.clone() else {
                    return self.fail(&owner, "Model worker unavailable".into(), now);
                };
                match client.try_submit(
                    Lane::Cpu,
                    JobCost {
                        input_bytes: 4 * WINDOW,
                        result_bytes: 256 * 1024,
                    },
                    *job,
                ) {
                    Ok(receipt) => self.pending = Some(Pending::Parsing(owner, receipt)),
                    Err(rejected) if rejected.reason == ilium_execution::RejectReason::Busy => {
                        self.pending = Some(Pending::ParseReady(owner, Box::new(rejected.value)))
                    }
                    Err(rejected) => {
                        return self.fail(
                            &owner,
                            format!("Model parser admission: {:?}", rejected.reason),
                            now,
                        );
                    }
                }
            }
            Pending::Parsing(owner, mut receipt) => match receipt.try_take() {
                JobPoll::Pending => self.pending = Some(Pending::Parsing(owner, receipt)),
                JobPoll::Lost | JobPoll::Taken => {
                    return self.fail(&owner, "Model parser result unavailable".into(), now);
                }
                JobPoll::Ready(outcome) => {
                    let (outcome, hold) = outcome.into_parts();
                    if !self.live(&owner) {
                        return false;
                    }
                    match outcome {
                        JobOutcome::Finished(Ok(parsed)) => {
                            let entry = self.entries.get_mut(&owner.pane).expect("live owner");
                            let previous = entry.model.clone();
                            let was_scanning = entry.scan.is_some();
                            match parsed {
                                Parsed::Continue(scan) => {
                                    // A newer completed record remains unexamined.
                                    // Preserve prior evidence internally, but render fallback during scanning.
                                    entry.scan = Some(scan);
                                    entry.due = now;
                                }
                                Parsed::Complete { file, model, reset } => {
                                    if model.is_some() || reset {
                                        entry.model = model;
                                    }
                                    entry.model_is_statusline_observation = false;
                                    entry.file = Some(file);
                                    entry.scan = None;
                                    entry.diagnostic = None;
                                    entry.due = now + REFRESH;
                                }
                            }
                            drop(hold);
                            return previous != entry.model || entry.scan.is_some() || was_scanning;
                        }
                        JobOutcome::Finished(Err(error)) => {
                            drop(hold);
                            return self.fail(&owner, error, now);
                        }
                        _ => {
                            drop(hold);
                            return self.fail(
                                &owner,
                                "Model parsing cancelled or failed".into(),
                                now,
                            );
                        }
                    }
                }
            },
        }
        false
    }
    fn fail(&mut self, owner: &Owner, error: String, now: Instant) -> bool {
        if !self.live(owner) {
            return false;
        }
        let entry = self.entries.get_mut(&owner.pane).expect("live owner");
        let changed = entry.model.take().is_some();
        entry.claude_stamps = None;
        entry.watch = Default::default();
        entry.file = None;
        entry.scan = None;
        entry.diagnostic = Some(error);
        entry.due = now + REFRESH;
        changed
    }
}
impl Drop for SessionModelCache {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

/// Whether the shared transcript watcher vouches that this entry's inputs are
/// unchanged since its last complete read, so a read job would only report
/// `Unchanged`. Never true without a baseline, during a scan, or after a
/// failure (which clears the stamp).
fn entry_unchanged_by_watch(entry: &Entry) -> bool {
    let has_baseline = match entry.request.class {
        AgentClass::Claude => entry.claude_stamps.is_some(),
        AgentClass::Codex => entry.file.is_some(),
        _ => false,
    };
    has_baseline && entry.scan.is_none() && entry.watch.unchanged()
}

fn model_supported_class(class: &AgentClass) -> bool {
    matches!(
        class,
        AgentClass::Claude | AgentClass::Codex | AgentClass::Antigravity
    )
}

/// The user's home directory does not change while the client runs.
fn model_home() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| {
        directories::BaseDirs::new().map(|directories| directories.home_dir().to_path_buf())
    })
    .as_deref()
}

impl crate::app::App {
    #[cfg(test)]
    fn live_model_contexts(&self) -> BTreeMap<NodeId, StatsRequest> {
        (*self.model_contexts().0).clone()
    }

    /// Live supported agent panes with their identities, plus a memo epoch
    /// that changes whenever the map does. The map is rebuilt only when a
    /// borrowed comparison against the current tree, agent identities and
    /// settings finds a difference, so ticks and frames allocate nothing in
    /// the steady state.
    fn model_contexts(&self) -> (Arc<BTreeMap<NodeId, StatsRequest>>, u64) {
        let enabled = self.ui_settings.agent_tree_model_icons;
        let home = if enabled { model_home() } else { None };
        let mut memo = self.session_models.context_memo.borrow_mut();
        if let Some(memo) = memo.as_ref() {
            let current = if home.is_none() {
                memo.contexts.is_empty()
            } else {
                self.model_contexts_match(&memo.contexts)
            };
            if current {
                return (memo.contexts.clone(), memo.epoch);
            }
        }
        #[cfg(test)]
        self.session_models
            .context_rebuilds
            .set(self.session_models.context_rebuilds.get() + 1);
        let contexts = Arc::new(match home {
            None => BTreeMap::new(),
            Some(home) => self
                .tree
                .panes()
                .filter_map(|node| {
                    let (class, session_id, project_path) =
                        self.known_agent_history_context(node.id)?;
                    model_supported_class(&class).then_some((
                        node.id,
                        StatsRequest {
                            transcript_hint: None,
                            class,
                            session_id,
                            project_path,
                            home: home.to_path_buf(),
                        },
                    ))
                })
                .collect(),
        });
        let epoch = memo.as_ref().map_or(1, |memo| memo.epoch + 1);
        *memo = Some(ContextMemo {
            epoch,
            contexts: contexts.clone(),
        });
        (contexts, epoch)
    }

    fn model_contexts_match(&self, cached: &BTreeMap<NodeId, StatsRequest>) -> bool {
        let mut matched = 0;
        for node in self.tree.panes() {
            let Some((class, session_id, project_path)) =
                self.known_agent_history_context_ref(node.id)
            else {
                continue;
            };
            if !model_supported_class(class) {
                continue;
            }
            let same = cached.get(&node.id).is_some_and(|request| {
                request.class == *class
                    && request.session_id == session_id
                    && request.project_path == project_path
            });
            if !same {
                return false;
            }
            matched += 1;
        }
        matched == cached.len()
    }

    fn live_codex_screens(
        &self,
        contexts: &BTreeMap<NodeId, StatsRequest>,
    ) -> BTreeMap<NodeId, CodexScreen> {
        contexts
            .iter()
            .filter_map(|(pane, request)| {
                if request.class != AgentClass::Codex {
                    return None;
                }
                let Some(crate::app::PaneRuntime::Terminal(view)) = self.panes.get(pane) else {
                    return None;
                };
                let key = view.screen_scan_key();
                let unchanged = self.session_models.codex_screen_keys.get(pane).is_some_and(
                    |(seen_request, seen_key)| seen_request == request && *seen_key == key,
                );
                let contents = (!unchanged).then(|| {
                    #[cfg(test)]
                    self.session_models
                        .screen_copies
                        .set(self.session_models.screen_copies.get() + 1);
                    view.with_screen(|screen| screen.contents())
                });
                Some((
                    *pane,
                    CodexScreen {
                        request: request.clone(),
                        key,
                        contents,
                    },
                ))
            })
            .collect()
    }

    pub(crate) fn tick_session_models(&mut self, now: Instant) -> bool {
        let (contexts, epoch) = self.model_contexts();
        let enabled = self.ui_settings.agent_tree_model_icons;
        if self.session_models.reconciled != Some((enabled, epoch)) {
            let claude_projects = contexts
                .values()
                .filter(|request| request.class == AgentClass::Claude)
                .map(|request| request.project_path.clone())
                .collect::<Vec<_>>();
            let executable = enabled.then(current_executable).flatten();
            match crate::claude_model_statusline::reconcile_app_setting(
                enabled,
                &claude_projects,
                executable.as_deref(),
            ) {
                Ok(()) => {
                    if crate::claude_model_statusline::app_setting_settled() {
                        self.session_models.reconciled = Some((enabled, epoch));
                    }
                }
                Err(error) => {
                    self.status_message = Some(format!(
                        "Claude model capture configuration could not be updated: {error}"
                    ));
                }
            }
        }
        let mut priority: BTreeSet<NodeId> = self.displayed_pane_ids().into_iter().collect();
        priority.extend(self.focused_pane_id());
        self.session_models.set_priority(priority);
        let screens = self
            .session_models
            .codex_screen_scan_is_due(now)
            .then(|| self.live_codex_screens(&contexts));
        let transcript_changed = self.session_models.tick_with(&contexts, now);
        let screen_changed = screens.is_some_and(|screens| {
            self.session_models
                .refresh_codex_screen_models(screens, now)
        });
        transcript_changed | screen_changed
    }

    pub(crate) fn current_tree_models(&self) -> std::collections::HashMap<NodeId, String> {
        self.model_contexts()
            .0
            .iter()
            .filter_map(|(pane, request)| {
                if request.class == AgentClass::Codex {
                    return self
                        .session_models
                        .codex_screen_model(*pane, request)
                        .map(|model| (*pane, model.to_owned()));
                }
                self.session_models
                    .model(*pane, request)
                    .map(|model| (*pane, model.to_owned()))
            })
            .collect()
    }
}

/// The running client binary does not move while it runs; resolving it once
/// keeps the per-tick model reconciliation free of a filesystem call.
fn current_executable() -> Option<std::path::PathBuf> {
    static EXECUTABLE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    EXECUTABLE
        .get_or_init(|| std::env::current_exe().ok())
        .clone()
}

/// Codex's default TUI status line places the selected model first and joins
/// status items with ` · `. Limit inspection to the visible footer area and
/// require the same model family the toolbar can render; absent or custom
/// status lines deliberately leave the tree on its provider fallback.
fn codex_status_line_model(contents: &str) -> Option<String> {
    contents
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| {
            let leading_segment = line.split_once(" · ")?.0.trim();
            let candidate = leading_segment.split_ascii_whitespace().next()?;
            // The status line reports an API model identifier (for example,
            // `gpt-6.1-sol`), while short toolbar labels such as `Sol` are
            // ambiguous in terminal output and can also occur in conversation
            // text. Only accept the canonical identifier form here.
            if !candidate
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gpt-"))
            {
                return None;
            }
            crate::agent_toolbar::model_icon_glyph(
                AgentClass::Codex,
                candidate,
                &crate::icon_settings::IconSettings::default(),
            )?;
            Some(candidate.to_owned())
        })
}

struct ReadWindow {
    request: StatsRequest,
    previous: Option<FileState>,
    previous_claude_stamps: Option<ClaudeStamps>,
    scan: Option<Scan>,
    canonical: Arc<ilium_agent_session::CanonicalPathMemo>,
    storage: Arc<StorageAdmission>,
    #[cfg(test)]
    claude_config_dir: Option<PathBuf>,
    #[cfg(test)]
    watch_for_test: Option<ilium_platform::file_watch::FileWatchHandle>,
}
enum ReadResult {
    /// Nothing changed; `watch` holds the tokens taken before this check.
    Unchanged {
        watch: crate::transcript_watch::WatchStamp,
    },
    Window(Window),
    RecordedModel {
        model: Option<String>,
        claude_stamps: Option<ClaudeStamps>,
        watch: crate::transcript_watch::WatchStamp,
    },
}
struct Window {
    class: AgentClass,
    file: FileState,
    start: u64,
    end: u64,
    floor: u64,
    top: Option<u64>,
    reset: bool,
    bytes: Vec<u8>,
    /// Watcher token taken before this window was read.
    watch: crate::transcript_watch::WatchStamp,
    _storage: Arc<StorageAdmission>,
}
impl ReadWindow {
    fn begin_watch(&self) -> crate::transcript_watch::WatchStamp {
        #[cfg(test)]
        if let Some(handle) = &self.watch_for_test {
            return crate::transcript_watch::WatchStamp::with_handle(Some(handle.clone()));
        }
        crate::transcript_watch::WatchStamp::begin()
    }

    fn claude_config_dir(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(config_dir) = &self.claude_config_dir {
            return Some(config_dir.clone());
        }
        ilium_platform::paths::config_dir()
    }

    /// Reads the bridge's recorded model, skipping the verification when the
    /// registry and the session's observation have identical metadata to the
    /// last full verification (a changed model rewrites the observation).
    fn read_claude_model(&self) -> Result<ReadResult, String> {
        let request = &self.request;
        let Some(config_dir) = self.claude_config_dir() else {
            // Reproduce the library's own error for a missing configuration.
            crate::claude_model_statusline::model_for_verified_session(
                &request.home,
                &request.project_path,
                &request.session_id,
            )
            .map_err(|error| error.to_string())?;
            return Err("Ilium configuration directory is unavailable".into());
        };
        let paths = crate::claude_model_statusline::model_verification_paths(
            &request.home,
            &request.session_id,
            &config_dir,
        )
        .ok();
        // Watch both inputs before stamping them: a later rewrite is reported.
        let mut watch = self.begin_watch();
        match &paths {
            Some(paths) => paths.iter().for_each(|path| watch.file(path)),
            None => watch.invalidate(),
        }
        let stamps = paths.map(|paths| paths.map(|path| claude_input_stamp(&path)));
        if stamps.is_some() && stamps == self.previous_claude_stamps {
            return Ok(ReadResult::Unchanged { watch });
        }
        // Stamps precede the read: a change in between is seen next time.
        let model = crate::claude_model_statusline::model_for_verified_session_in_config(
            &request.home,
            &request.project_path,
            &request.session_id,
            &config_dir,
        )
        .map_err(|error| error.to_string())?;
        Ok(ReadResult::RecordedModel {
            model,
            claude_stamps: stamps,
            watch,
        })
    }
}

fn claude_input_stamp(path: &Path) -> Option<Stamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| Stamp::read(&meta))
}

impl Job for ReadWindow {
    type Output = ReadResult;
    type Error = String;
    fn run(self, context: JobContext) -> Result<Self::Output, String> {
        if context.stop_requested() {
            return Err("Model read cancelled".into());
        }
        // Claude's model comes from its own inputs; no locator is needed.
        if self.request.class == AgentClass::Claude {
            return self.read_claude_model();
        }
        let locator = TranscriptLocator::new_bounded_memoized(
            &self.request.home,
            &self.request.project_path,
            TranscriptReadLimits {
                line_bytes: WINDOW,
                total_read_bytes: 16 * WINDOW,
                scanned_entries: 1_000_000,
                retained_path_bytes: WINDOW,
            },
            Arc::clone(&self.canonical),
        );
        if self.request.class == AgentClass::Antigravity {
            let transcript = locator
                .transcript_for_session(&self.request.class, &self.request.session_id)
                .filter(|transcript| transcript.session_id == self.request.session_id)
                .ok_or_else(|| "No verified Antigravity conversation yet".to_owned())?;
            let model = crate::antigravity_model_statusline::model_for_verified_session(
                &self.request.home,
                &self.request.project_path,
                &transcript.session_id,
            )
            .map_err(|error| error.to_string())?;
            return Ok(ReadResult::RecordedModel {
                model,
                claude_stamps: None,
                watch: Default::default(),
            });
        }
        let previous_path = self
            .scan
            .as_ref()
            .map(|scan| &scan.file.path)
            .or_else(|| self.previous.as_ref().map(|file| &file.path));
        let transcript = previous_path
            .and_then(|path| locator.transcript_from_path(&self.request.class, path))
            .filter(|transcript| transcript.session_id == self.request.session_id)
            .or_else(|| {
                locator.transcript_for_session(&self.request.class, &self.request.session_id)
            });
        if locator.read_limit_reached() {
            return Err(
                "Model transcript discovery did not establish ownership within its limits".into(),
            );
        }
        let transcript = transcript.ok_or_else(|| "No verified model transcript yet".to_owned())?;
        if transcript.path.capacity() > MAX_PATH {
            return Err("Model transcript path exceeds bounds".into());
        }
        // Watch before the `fstat` and the read: a later write is reported.
        let mut watch = self.begin_watch();
        watch.file(&transcript.path);
        let mut reader = File::open(&transcript.path).map_err(|error| error.to_string())?;
        let stamp = Stamp::read(&reader.metadata().map_err(|error| error.to_string())?);
        let previous = self
            .previous
            .filter(|file| file.path == transcript.path && stamp.can_extend(&file.stamp));
        let scan = self
            .scan
            .filter(|scan| scan.file.path == transcript.path && stamp.can_extend(&scan.file.stamp));
        if scan.is_none() && previous.as_ref().is_some_and(|file| file.stamp == stamp) {
            return Ok(ReadResult::Unchanged { watch });
        }
        let (end, floor, top, reset, snapshot_stamp) = match scan {
            Some(scan) => (
                scan.end,
                scan.floor,
                Some(scan.top),
                scan.reset,
                scan.file.stamp,
            ),
            None => (
                stamp.length,
                previous.as_ref().map_or(0, |file| file.complete_end),
                None,
                previous.is_none(),
                stamp,
            ),
        };
        let start = end.saturating_sub(WINDOW as u64).max(floor);
        reader
            .seek(SeekFrom::Start(start))
            .map_err(|error| error.to_string())?;
        let mut bytes = vec![0; (end - start) as usize];
        reader
            .read_exact(&mut bytes)
            .map_err(|error| error.to_string())?;
        if context.stop_requested() {
            return Err("Model read cancelled".into());
        }
        Ok(ReadResult::Window(Window {
            class: self.request.class,
            file: FileState {
                path: transcript.path,
                stamp: snapshot_stamp,
                complete_end: 0,
            },
            start,
            end,
            floor,
            top,
            reset,
            bytes,
            watch,
            _storage: self.storage,
        }))
    }
}
struct ParseWindow {
    class: AgentClass,
    window: Window,
}
enum Parsed {
    Continue(Scan),
    Complete {
        file: FileState,
        model: Option<String>,
        reset: bool,
    },
}
impl Job for ParseWindow {
    type Output = Parsed;
    type Error = String;
    fn run(self, context: JobContext) -> Result<Parsed, String> {
        parse_window(self.class, self.window, || context.stop_requested())
    }
}
fn parse_window(
    class: AgentClass,
    mut window: Window,
    cancelled: impl Fn() -> bool,
) -> Result<Parsed, String> {
    // A non-newline-terminated tail is incomplete and must be re-read on append.
    let end = window
        .bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    if end == 0 && window.start > window.floor {
        return Err("Latest model evidence exceeds the 1 MiB record bound".into());
    }
    let top = window.top.unwrap_or(window.start + end as u64);
    let begin = if window.start == window.floor {
        0
    } else {
        window.bytes[..end]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(end, |index| index + 1)
    };
    for line in window.bytes[begin..end].rsplit(|byte| *byte == b'\n') {
        if cancelled() {
            return Err("Model parsing cancelled".into());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(model) = parse_model_record(&class, line)? {
            window.file.complete_end = top;
            return Ok(Parsed::Complete {
                file: window.file,
                model: Some(model),
                reset: window.reset,
            });
        }
    }
    if window.start == window.floor {
        window.file.complete_end = top;
        return Ok(Parsed::Complete {
            file: window.file,
            model: None,
            reset: window.reset,
        });
    }
    let next = window.start + begin as u64;
    if next >= window.end {
        return Err("Latest model evidence exceeds the 1 MiB record bound".into());
    }
    Ok(Parsed::Continue(Scan {
        file: window.file,
        end: next,
        floor: window.floor,
        top,
        reset: window.reset,
    }))
}

#[derive(Deserialize)]
struct RecordKind<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
}
#[derive(Deserialize)]
struct AssistantRecord<'a> {
    #[serde(borrow)]
    message: Option<ModelField<'a>>,
}
#[derive(Deserialize)]
struct ContextRecord<'a> {
    #[serde(borrow)]
    payload: Option<ModelField<'a>>,
}
#[derive(Deserialize)]
struct ModelField<'a> {
    model: Option<&'a str>,
}
/// Pure CPU parser. Unknown fields are skipped without retaining tool output.
fn parse_model_record(class: &AgentClass, line: &[u8]) -> Result<Option<String>, String> {
    let invalid = |_| "Incomplete or malformed model evidence".to_owned();
    let record: RecordKind<'_> = serde_json::from_slice(line).map_err(invalid)?;
    let model = match (class, record.kind) {
        (AgentClass::Claude, Some("assistant")) if !record.sidechain => {
            let record: AssistantRecord<'_> = serde_json::from_slice(line).map_err(invalid)?;
            record.message.and_then(|message| message.model)
        }
        (AgentClass::Codex, Some("turn_context")) => {
            let record: ContextRecord<'_> = serde_json::from_slice(line).map_err(invalid)?;
            record.payload.and_then(|payload| payload.model)
        }
        _ => None,
    };
    match model {
        Some("<synthetic>") | None => Ok(None),
        Some(model) if model.len() <= 256 => Ok(Some(model.to_owned())),
        Some(_) => Err("Recorded model identifier exceeds 256 bytes".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ilium_core::{AgentActivity, PaneContentKind, PaneStatus, ROOT_ID};
    use ilium_execution::{
        ClientLimits, Execution, ExecutionConfig, LaneConfig, QuotaGroup, QuotaLimits, ShutdownMode,
    };

    fn isolated_execution() -> (Execution, Client) {
        let quota = QuotaGroup::new(QuotaLimits {
            clients: 1,
            jobs: 16,
            service_jobs: 0,
            input_bytes: 64 * WINDOW,
            result_bytes: 16 * WINDOW,
            worker_threads: 2,
            // The admission also reserves bank metadata, in addition to both
            // workers' resident memory.
            worker_bytes: 8 * WINDOW,
        });
        let lane = |threads| LaneConfig {
            threads,
            queue_slots: if threads == 0 { 0 } else { 4 },
            priority: None,
            resident_bytes_per_thread: if threads == 0 { 0 } else { 2 * WINDOW },
        };
        let owner = Execution::start(
            quota,
            ExecutionConfig {
                cpu: lane(1),
                io: lane(1),
                service: lane(0),
            },
        )
        .unwrap();
        let client = owner
            .client(ClientLimits {
                jobs: 8,
                service_jobs: 0,
                input_bytes: 64 * WINDOW,
                result_bytes: 16 * WINDOW,
            })
            .unwrap();
        (owner, client)
    }

    fn request(session: &str) -> StatsRequest {
        StatsRequest {
            transcript_hint: None,
            class: AgentClass::Codex,
            session_id: session.into(),
            project_path: "/work".into(),
            home: "/home/test".into(),
        }
    }

    #[test]
    fn enabled_model_icons_request_antigravity_without_enabling_stats_support() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::from_activity(AgentClass::Antigravity, AgentActivity::Idle, None),
            )
            .unwrap();
        app.agent_session_ids
            .insert(pane, "33333333-3333-4333-8333-333333333333".to_string());
        assert!(app.live_model_contexts().is_empty());
        app.ui_settings.agent_tree_model_icons = true;

        assert!(app.session_stats_request(pane).is_none());
        let contexts = app.live_model_contexts();
        let request = contexts.get(&pane).expect("Antigravity model request");
        assert_eq!(request.class, AgentClass::Antigravity);
        assert_eq!(request.session_id, "33333333-3333-4333-8333-333333333333");
        assert_eq!(request.project_path, std::path::PathBuf::from("/work"));
    }

    #[test]
    fn enabled_model_icons_include_verified_unavailable_sessions() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        let session_id = "33333333-3333-4333-8333-333333333333";
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::AgentUnavailable(Box::new(ilium_core::AgentRecovery {
                    last_known_state: ilium_core::AgentState::from_activity(
                        AgentClass::Claude,
                        AgentActivity::Idle,
                        None,
                    ),
                    process: ilium_core::AgentProcessKey {
                        class: AgentClass::Claude,
                        process_id: 42,
                        started_at_unix_seconds: 1,
                    },
                    availability: ilium_core::AgentAvailability::Exited(
                        ilium_core::AgentExitOutcome::ExitCode(0),
                    ),
                    signal_name: None,
                    session_id: Some(session_id.into()),
                    last_prompt: None,
                    previous_exact_prompt: None,
                    latest_prompt_unavailable: false,
                })),
            )
            .unwrap();
        assert!(app.live_model_contexts().is_empty());
        app.ui_settings.agent_tree_model_icons = true;

        let contexts = app.live_model_contexts();
        let request = contexts
            .get(&pane)
            .expect("verified retained model request");
        assert_eq!(request.class, AgentClass::Claude);
        assert_eq!(request.session_id, session_id);
        assert_eq!(request.project_path, std::path::PathBuf::from("/work"));
    }

    #[test]
    fn active_claude_uses_provider_fallback_until_live_model_is_observed() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None),
            )
            .unwrap();
        app.agent_session_ids
            .insert(pane, "33333333-3333-4333-8333-333333333333".to_string());
        app.ui_settings.agent_tree_model_icons = true;

        let contexts = app.live_model_contexts();
        assert_eq!(
            contexts.get(&pane).expect("active Claude context").class,
            AgentClass::Claude
        );
        app.session_models.tick(contexts, Instant::now());
        app.session_models.entries.get_mut(&pane).unwrap().model = Some("claude-sonnet-5".into());

        assert!(
            !app.current_tree_models().contains_key(&pane),
            "an active Claude session must not show a stale transcript model before a live status-line observation"
        );
    }

    #[test]
    fn active_claude_uses_then_invalidates_verified_statusline_model() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None),
            )
            .unwrap();
        app.agent_session_ids
            .insert(pane, "44444444-4444-4444-8444-444444444444".to_string());
        app.ui_settings.agent_tree_model_icons = true;

        let contexts = app.live_model_contexts();
        app.session_models.tick(contexts, Instant::now());
        let entry = app.session_models.entries.get_mut(&pane).unwrap();
        entry.model = Some("claude-opus-4-1".into());
        entry.model_is_statusline_observation = true;

        assert_eq!(
            app.current_tree_models().get(&pane).map(String::as_str),
            Some("claude-opus-4-1")
        );

        app.session_models.invalidate_model_icons();

        assert!(!app.current_tree_models().contains_key(&pane));
    }

    #[test]
    fn model_icon_transition_clears_models_for_every_provider() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let panes = [
            AgentClass::Claude,
            AgentClass::Codex,
            AgentClass::Antigravity,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, class)| {
            let pane = app
                .tree
                .add_pane(group, format!("agent-{index}"), PaneContentKind::Terminal)
                .unwrap();
            let mut request = request(&format!("session-{index}"));
            request.class = class;
            (pane, request)
        })
        .collect::<BTreeMap<_, _>>();
        app.ui_settings.agent_tree_model_icons = true;
        app.session_models.tick(panes.clone(), Instant::now());
        for (pane, entry) in &mut app.session_models.entries {
            entry.model = Some("claude-opus-4-1".into());
            entry.model_is_statusline_observation = true;
            app.session_models
                .codex_screen_models
                .insert(*pane, (panes[pane].clone(), "gpt-5".into()));
        }

        let mut settings = app.ui_settings.clone();
        settings.agent_tree_model_icons = false;
        app.apply_ui_settings(settings);

        assert!(
            app.session_models.entries.is_empty(),
            "turning model icons off must discard cached model observations for every provider"
        );
        assert!(
            app.session_models.codex_screen_models.is_empty(),
            "turning model icons off must discard cached Codex screen observations"
        );
    }

    #[test]
    fn unavailable_codex_uses_retained_footer_model_and_never_transcript_history() {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        let session_id = "33333333-3333-4333-8333-333333333333";
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::AgentUnavailable(Box::new(ilium_core::AgentRecovery {
                    last_known_state: ilium_core::AgentState::from_activity(
                        AgentClass::Codex,
                        AgentActivity::Idle,
                        None,
                    ),
                    process: ilium_core::AgentProcessKey {
                        class: AgentClass::Codex,
                        process_id: 42,
                        started_at_unix_seconds: 1,
                    },
                    availability: ilium_core::AgentAvailability::Exited(
                        ilium_core::AgentExitOutcome::ExitCode(0),
                    ),
                    signal_name: None,
                    session_id: Some(session_id.into()),
                    last_prompt: None,
                    previous_exact_prompt: None,
                    latest_prompt_unavailable: false,
                })),
            )
            .unwrap();
        app.ui_settings.agent_tree_model_icons = true;

        let footer = "gpt-6-luna high · ~/work";
        let mut view = crate::terminal_view::TerminalView::new(24, 80);
        view.apply_replay(footer.as_bytes(), 1, true);
        app.panes
            .insert(pane, crate::app::PaneRuntime::Terminal(Box::new(view)));

        let contexts = app.live_model_contexts();
        let request = contexts
            .get(&pane)
            .expect("verified retained Codex context")
            .clone();
        let now = Instant::now();
        let screens = app.live_codex_screens(&contexts);
        assert_eq!(
            screens
                .get(&pane)
                .and_then(|screen| screen.contents.as_deref())
                .and_then(codex_status_line_model),
            Some("gpt-6-luna".into()),
        );
        assert!(app.session_models.refresh_codex_screen_models(screens, now));
        app.session_models.entries.insert(
            pane,
            Entry {
                request: request.clone(),
                generation: 0,
                model: Some("gpt-6.1-sol".into()),
                model_is_statusline_observation: false,
                diagnostic: None,
                file: None,
                scan: None,
                claude_stamps: None,
                watch: Default::default(),
                canonical: Arc::default(),
                due: now,
                _storage: Arc::new(
                    crate::execution::process_quota()
                        .reserve_external_storage(2 * WINDOW)
                        .unwrap(),
                ),
            },
        );

        assert_eq!(
            app.current_tree_models().get(&pane).map(String::as_str),
            Some("gpt-6-luna"),
            "the retained terminal footer is the selected model; transcript history is stale"
        );

        app.panes.remove(&pane);
        let no_screen_scan = now + CODEX_SCREEN_REFRESH;
        let screens = app.live_codex_screens(&contexts);
        assert!(screens.is_empty());
        assert!(app
            .session_models
            .refresh_codex_screen_models(screens, no_screen_scan));
        assert!(
            !app.current_tree_models().contains_key(&pane),
            "without a retained terminal footer, stale transcript history must use provider fallback"
        );

        let mut unknown_view = crate::terminal_view::TerminalView::new(24, 80);
        unknown_view.apply_replay("unknown-model high · ~/work".as_bytes(), 2, true);
        app.panes.insert(
            pane,
            crate::app::PaneRuntime::Terminal(Box::new(unknown_view)),
        );
        let next_scan = no_screen_scan + CODEX_SCREEN_REFRESH;
        let screens = app.live_codex_screens(&contexts);
        assert!(!app
            .session_models
            .refresh_codex_screen_models(screens, next_scan));
        assert!(
            !app.current_tree_models().contains_key(&pane),
            "an unknown retained footer must use the provider icon instead of a historical model"
        );
    }

    fn write_codex_model_transcript(
        home: &std::path::Path,
        project: &std::path::Path,
        id: &str,
        model: &str,
    ) {
        let directory = home.join(".codex").join("sessions").join("2026/10/07");
        std::fs::create_dir_all(&directory).unwrap();
        let metadata = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": id, "cwd": project}
        });
        let context = serde_json::json!({
            "type": "turn_context",
            "payload": {"model": model}
        });
        let path = directory.join(format!("rollout-2026-10-07T10-00-00-{id}.jsonl"));
        std::fs::write(path, format!("{metadata}\n{context}\n")).unwrap();
    }
    fn window(bytes: &[u8], floor: u64) -> Window {
        Window {
            class: AgentClass::Codex,
            file: FileState {
                path: "/fixture.jsonl".into(),
                stamp: Stamp {
                    length: floor + bytes.len() as u64,
                    modified: None,
                    created: None,
                    #[cfg(unix)]
                    identity: (1, 2),
                },
                complete_end: 0,
            },
            start: floor,
            end: floor + bytes.len() as u64,
            floor,
            top: None,
            reset: floor == 0,
            bytes: bytes.to_vec(),
            watch: Default::default(),
            _storage: Arc::new(
                crate::execution::process_quota()
                    .reserve_external_storage(2 * WINDOW)
                    .unwrap(),
            ),
        }
    }
    #[test]
    fn latest_completed_context_wins_and_partial_tail_is_revisited() {
        let bytes = b"{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6-sol\"}}\n{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6-astra\"}}\n{\"type\":\"turn_context\"";
        let Parsed::Complete { file, model, .. } =
            parse_window(AgentClass::Codex, window(bytes, 0), || false).unwrap()
        else {
            panic!("complete fixture")
        };
        assert_eq!(model.as_deref(), Some("gpt-6-astra"));
        assert!(file.complete_end < bytes.len() as u64);
        let appended = b"{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6-luna\"}}\n";
        let Parsed::Complete { model, reset, .. } = parse_window(
            AgentClass::Codex,
            window(appended, file.complete_end),
            || false,
        )
        .unwrap() else {
            panic!("complete suffix")
        };
        assert_eq!(model.as_deref(), Some("gpt-6-luna"));
        assert!(!reset);
    }
    #[test]
    fn claude_sidechain_and_synthetic_messages_do_not_replace_main_model() {
        for line in [
            br#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-opus-4"}}"#
                .as_slice(),
            br#"{"type":"assistant","message":{"model":"<synthetic>"}}"#.as_slice(),
            br#"{"type":"user","message":"plain user message"}"#.as_slice(),
        ] {
            assert_eq!(parse_model_record(&AgentClass::Claude, line).unwrap(), None);
        }
        assert_eq!(
            parse_model_record(
                &AgentClass::Claude,
                br#"{"type":"assistant","message":{"model":"claude-sonnet-5"}}"#
            )
            .unwrap()
            .as_deref(),
            Some("claude-sonnet-5")
        );
    }
    #[test]
    fn forty_sessions_retain_small_model_records_without_stats_cache_capacity() {
        let now = Instant::now();
        let mut cache = SessionModelCache::default();
        let contexts: BTreeMap<_, _> = (0..40)
            .map(|id| (NodeId(id), request(&format!("session-{id}"))))
            .collect();
        cache.tick(contexts.clone(), now);
        assert_eq!(cache.entries.len(), 40);
        for entry in cache.entries.values_mut() {
            entry.model = Some("gpt-6-sol".into());
        }
        for (pane, context) in &contexts {
            assert_eq!(cache.model(*pane, context), Some("gpt-6-sol"));
        }
        cache.tick(BTreeMap::new(), now);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn replacing_a_session_on_the_same_pane_requests_a_redraw() {
        let now = Instant::now();
        let mut cache = SessionModelCache::default();
        let original = request("original");
        assert!(!cache.tick(BTreeMap::from([(NodeId(1), original.clone())]), now));
        cache.entries.get_mut(&NodeId(1)).unwrap().model = Some("gpt-6-sol".into());

        let replacement = request("replacement");
        assert!(cache.tick(
            BTreeMap::from([(NodeId(1), replacement.clone())]),
            now + Duration::from_millis(1),
        ));
        assert_eq!(cache.model(NodeId(1), &original), None);
        assert_eq!(cache.model(NodeId(1), &replacement), None);
    }

    #[test]
    fn model_icons_read_mixed_provider_models_with_more_than_sixteen_sessions() {
        let home = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let mut contexts = BTreeMap::new();
        let mut expected_models = BTreeMap::new();
        let antigravity_conversations = home.path().join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&antigravity_conversations).unwrap();
        crate::antigravity_model_statusline::enable_capture_for_test(home.path()).unwrap();
        for index in 0..21_u64 {
            let id = format!("00000000-0000-4000-8000-{index:012x}");
            let (class, model) = match index % 3 {
                0 => (AgentClass::Codex, "gpt-6.1-sol"),
                1 => (AgentClass::Claude, "claude-opus-4-1"),
                _ => (AgentClass::Antigravity, "Gemini 3.8 Flash (High)"),
            };
            match class {
                AgentClass::Codex => {
                    write_codex_model_transcript(home.path(), &project_path, &id, model);
                }
                AgentClass::Claude => {
                    crate::claude_model_statusline::record_model_observation_for_test(
                        config.path(),
                        home.path(),
                        &id,
                        &project_path,
                        model,
                    )
                    .unwrap();
                }
                AgentClass::Antigravity => {
                    std::fs::write(
                        antigravity_conversations.join(format!("{id}.db")),
                        "opaque SQLite fixture",
                    )
                    .unwrap();
                    use std::io::Write as _;
                    writeln!(
                        std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(home.path().join(".gemini/antigravity-cli/history.jsonl"))
                            .unwrap(),
                        "{}",
                        serde_json::json!({
                            "conversationId": id,
                            "workspace": project_path,
                        })
                    )
                    .unwrap();
                    crate::antigravity_model_statusline::record_observation_for_test(
                        home.path(),
                        &id,
                        &project_path,
                        model,
                    )
                    .unwrap();
                }
                _ => unreachable!("test only creates supported providers"),
            }
            expected_models.insert(NodeId(index), model);
            contexts.insert(
                NodeId(index),
                StatsRequest {
                    transcript_hint: None,
                    class,
                    session_id: id,
                    project_path: project_path.clone(),
                    home: home.path().to_path_buf(),
                },
            );
        }

        let (mut execution, client) = isolated_execution();
        let mut cache = SessionModelCache::default();
        cache.configure_execution(client);
        cache.configure_claude_config_dir_for_test(config.path().to_path_buf());
        let deadline = Instant::now() + Duration::from_secs(20);
        cache.tick(contexts.clone(), Instant::now());
        while contexts
            .keys()
            .any(|pane| cache.model(*pane, &contexts[pane]).is_none())
        {
            if Instant::now() >= deadline {
                let missing = contexts
                    .iter()
                    .filter(|(pane, request)| cache.model(**pane, request).is_none())
                    .map(|(pane, request)| {
                        format!(
                            "pane {} {:?} session {}",
                            pane.0, request.class, request.session_id
                        )
                    })
                    .collect::<Vec<_>>();
                panic!("mixed-provider models were not read: {missing:?}");
            }
            cache.tick(contexts.clone(), Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        for (pane, request) in &contexts {
            assert_eq!(cache.model(*pane, request), Some(expected_models[pane]));
        }

        drop(cache);
        execution.request_shutdown(ShutdownMode::Drain);
        assert_eq!(
            execution
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0
        );
    }

    #[test]
    fn antigravity_statusline_model_requires_a_matching_project_owned_conversation() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let other_project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let id = "12345678-abcd-ef01-2345-6789abcdef01";
        let conversation_dir = home.path().join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&conversation_dir).unwrap();
        std::fs::write(
            conversation_dir.join(format!("{id}.db")),
            "opaque SQLite fixture",
        )
        .unwrap();
        std::fs::write(
            home.path().join(".gemini/antigravity-cli/history.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "conversationId": id,
                    "workspace": project_path,
                })
            ),
        )
        .unwrap();
        crate::antigravity_model_statusline::enable_capture_for_test(home.path()).unwrap();
        crate::antigravity_model_statusline::record_observation_for_test(
            home.path(),
            id,
            &project_path,
            "Gemini 3.5 Flash (High)",
        )
        .unwrap();

        let request = StatsRequest {
            transcript_hint: None,
            class: AgentClass::Antigravity,
            session_id: id.into(),
            project_path: project_path.clone(),
            home: home.path().to_path_buf(),
        };
        let (mut execution, client) = isolated_execution();
        let mut cache = SessionModelCache::default();
        cache.configure_execution(client);
        let deadline = Instant::now() + Duration::from_secs(10);
        while cache.model(NodeId(1), &request).is_none() {
            assert!(
                Instant::now() < deadline,
                "Antigravity model was not captured"
            );
            cache.tick(
                BTreeMap::from([(NodeId(1), request.clone())]),
                Instant::now(),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            cache.model(NodeId(1), &request),
            Some("Gemini 3.5 Flash (High)")
        );

        let wrong_project = StatsRequest {
            project_path: ilium_platform::paths::canonicalize(other_project.path()).unwrap(),
            ..request.clone()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while cache.diagnostic(NodeId(1), &wrong_project).is_none() {
            assert!(
                Instant::now() < deadline,
                "wrong-project model scan did not finish"
            );
            cache.tick(
                BTreeMap::from([(NodeId(1), wrong_project.clone())]),
                Instant::now(),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(cache.model(NodeId(1), &wrong_project), None);

        drop(cache);
        execution.request_shutdown(ShutdownMode::Drain);
        assert_eq!(
            execution
                .join_until_background(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .remaining_workers,
            0
        );
    }
    #[test]
    fn stale_owner_cannot_apply_after_provider_project_or_session_change() {
        let now = Instant::now();
        let mut cache = SessionModelCache::default();
        let original = request("original");
        cache.tick(BTreeMap::from([(NodeId(1), original.clone())]), now);
        let owner = Owner {
            pane: NodeId(1),
            request: original.clone(),
            generation: cache.entries[&NodeId(1)].generation,
        };
        for replacement in [
            request("replacement"),
            StatsRequest {
                transcript_hint: None,
                class: AgentClass::Claude,
                ..original.clone()
            },
            StatsRequest {
                project_path: "/elsewhere".into(),
                ..original.clone()
            },
        ] {
            cache.tick(BTreeMap::from([(NodeId(1), replacement.clone())]), now);
            assert!(!cache.live(&owner));
            assert!(!cache.fail(&owner, "stale result".into(), now));
            assert!(cache.diagnostic(NodeId(1), &replacement).is_none());
        }
    }

    #[test]
    fn codex_status_line_reads_only_the_leading_current_model_segment() {
        assert_eq!(
            codex_status_line_model("gpt-6-astra high · ~/project · thread title"),
            Some("gpt-6-astra".to_owned())
        );
        assert_eq!(
            codex_status_line_model("/repo/gpt-6-luna · gpt-6-sol medium"),
            None
        );
    }

    #[test]
    fn codex_status_line_model_is_taken_only_from_the_terminal_footer() {
        assert_eq!(
            codex_status_line_model(
                "gpt-6.1-sol medium · ~/project\nworking on gpt-6-astra now\n> draft"
            ),
            None
        );
        assert_eq!(
            codex_status_line_model("conversation text\n\n  gpt-6-luna high · ~/project"),
            Some("gpt-6-luna".to_owned())
        );
    }

    #[test]
    fn codex_status_line_ignores_unknown_or_ambiguous_models() {
        assert_eq!(codex_status_line_model("gpt-6-nova · ~/project"), None);
        assert_eq!(codex_status_line_model("Sol · ~/project"), None);
        assert_eq!(codex_status_line_model("gpt-6-sol medium"), None);
    }

    #[test]
    fn codex_status_line_does_not_reuse_a_conversation_model_when_the_footer_is_unknown() {
        assert_eq!(
            codex_status_line_model(
                "gpt-6.1-sol medium · ~/project\nold conversation text\nunknown-model · ~/project"
            ),
            None
        );
    }

    fn claude_context(
        home: &std::path::Path,
        project: &std::path::Path,
        session: &str,
    ) -> StatsRequest {
        StatsRequest {
            transcript_hint: None,
            class: AgentClass::Claude,
            session_id: session.into(),
            project_path: project.to_path_buf(),
            home: home.to_path_buf(),
        }
    }

    /// Ticks at a fixed instant until the in-flight read finishes and every
    /// entry is waiting for its next deadline.
    fn drive(
        cache: &mut SessionModelCache,
        contexts: &BTreeMap<NodeId, StatsRequest>,
        now: Instant,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cache.tick_with(contexts, now);
            if cache.pending.is_none() && cache.entries.values().all(|entry| entry.due > now) {
                return;
            }
            assert!(Instant::now() < deadline, "model reads did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn unchanged_claude_inputs_are_not_re_read_and_changed_inputs_are() {
        let home = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let session = "55555555-5555-4555-8555-555555555555";
        let record = |model: &str| {
            crate::claude_model_statusline::record_model_observation_for_test(
                config.path(),
                home.path(),
                session,
                &project_path,
                model,
            )
            .unwrap();
        };
        record("claude-opus-4-1");
        let pane = NodeId(1);
        let contexts =
            BTreeMap::from([(pane, claude_context(home.path(), &project_path, session))]);
        let (_execution, client) = isolated_execution();
        let mut cache = SessionModelCache::default();
        cache.configure_execution(client);
        cache.configure_claude_config_dir_for_test(config.path().to_path_buf());
        let start = Instant::now();

        drive(&mut cache, &contexts, start);
        assert_eq!(cache.model(pane, &contexts[&pane]), Some("claude-opus-4-1"));
        assert_eq!((cache.jobs_submitted, cache.unchanged_results), (1, 0));

        drive(&mut cache, &contexts, start + Duration::from_secs(20));
        assert_eq!((cache.jobs_submitted, cache.unchanged_results), (2, 1));

        // Same inode, length and modification time, different bytes: only a
        // real re-read could notice, so this proves the gate skips it.
        let observation = crate::claude_model_statusline::model_verification_paths(
            home.path(),
            session,
            config.path(),
        )
        .unwrap()[1]
            .clone();
        let modified = std::fs::metadata(&observation).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&observation).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&observation)
            .unwrap();
        use std::io::Write as _;
        (&file)
            .write_all(text.replace("opus-4-1", "opus-4-2").as_bytes())
            .unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        drive(&mut cache, &contexts, start + Duration::from_secs(40));
        assert_eq!(cache.unchanged_results, 2);
        assert_eq!(cache.model(pane, &contexts[&pane]), Some("claude-opus-4-1"));

        // A real model change replaces the observation file and is re-read.
        record("claude-sonnet-5");
        drive(&mut cache, &contexts, start + Duration::from_secs(60));
        assert_eq!(cache.unchanged_results, 2);
        assert_eq!(cache.model(pane, &contexts[&pane]), Some("claude-sonnet-5"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn watched_claude_inputs_skip_the_read_job_until_they_change() {
        use ilium_platform::file_watch::{FileWatchConfig, FileWatcher};
        let home = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let session = "66666666-6666-4666-8666-666666666666";
        let record = |model: &str| {
            crate::claude_model_statusline::record_model_observation_for_test(
                config.path(),
                home.path(),
                session,
                &project_path,
                model,
            )
            .unwrap();
        };
        record("claude-opus-4-1");
        let watcher = FileWatcher::start(FileWatchConfig {
            coalesce: Duration::from_millis(5),
            ..FileWatchConfig::default()
        })
        .unwrap();
        let changes = watcher.handle().subscribe();
        let pane = NodeId(1);
        let contexts =
            BTreeMap::from([(pane, claude_context(home.path(), &project_path, session))]);
        let (_execution, client) = isolated_execution();
        let mut cache = SessionModelCache::default();
        cache.configure_execution(client);
        cache.configure_claude_config_dir_for_test(config.path().to_path_buf());
        cache.watch_for_test = Some(watcher.handle());
        cache.set_priority(BTreeSet::from([pane]));
        let start = Instant::now();

        drive(&mut cache, &contexts, start);
        assert_eq!(cache.model(pane, &contexts[&pane]), Some("claude-opus-4-1"));
        assert_eq!(cache.jobs_submitted, 1);

        // Nothing was written: no job, not even the two `lstat`s.
        drive(&mut cache, &contexts, start + Duration::from_secs(20));
        assert_eq!((cache.jobs_submitted, cache.watch_skips), (1, 1));

        let observation = crate::claude_model_statusline::model_verification_paths(
            home.path(),
            session,
            config.path(),
        )
        .unwrap()[1]
            .clone();
        record("claude-sonnet-5");
        let deadline = Instant::now() + Duration::from_secs(10);
        while changes
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("observation change")
            .path
            != observation
        {}
        drive(&mut cache, &contexts, start + Duration::from_secs(40));
        assert_eq!(cache.jobs_submitted, 2);
        assert_eq!(cache.model(pane, &contexts[&pane]), Some("claude-sonnet-5"));
    }

    #[test]
    fn hidden_claude_panes_back_off_while_displayed_panes_keep_the_base_rate() {
        let home = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let project_path = ilium_platform::paths::canonicalize(project.path()).unwrap();
        let mut contexts = BTreeMap::new();
        for index in 0..6_u64 {
            let session = format!("66666666-6666-4666-8666-{index:012x}");
            crate::claude_model_statusline::record_model_observation_for_test(
                config.path(),
                home.path(),
                &session,
                &project_path,
                "claude-opus-4-1",
            )
            .unwrap();
            contexts.insert(
                NodeId(index),
                claude_context(home.path(), &project_path, &session),
            );
        }
        let (_execution, client) = isolated_execution();
        let mut cache = SessionModelCache::default();
        cache.configure_execution(client);
        cache.configure_claude_config_dir_for_test(config.path().to_path_buf());
        cache.set_priority(BTreeSet::from([NodeId(5)]));
        let start = Instant::now();
        // One simulated minute in 3 s steps; before this change every pane
        // was fully re-verified at every step (6 panes x 20 steps = 120).
        for step in 0..20_u64 {
            drive(&mut cache, &contexts, start + Duration::from_secs(step * 3));
        }
        let full_reads = cache.jobs_submitted - cache.unchanged_results;
        eprintln!(
            "claude model reads per simulated minute, 6 panes (1 displayed): jobs={} full_verifications={} (baseline 120 jobs, 120 full)",
            cache.jobs_submitted, full_reads
        );
        assert_eq!(full_reads, 6, "each pane is verified in full exactly once");
        assert!(cache.jobs_submitted <= 120 / 2, "{}", cache.jobs_submitted);
        assert!(
            cache.jobs_submitted >= 20,
            "the displayed pane keeps its 3 s rate"
        );
    }

    fn app_with_agent_pane(class: AgentClass) -> (crate::app::App, NodeId) {
        let mut app = crate::app::App::new("test-session".to_string(), "/work".into());
        let group = app.tree.add_group(ROOT_ID, "work").unwrap();
        let pane = app
            .tree
            .add_pane(group, "agent", PaneContentKind::Terminal)
            .unwrap();
        app.tree
            .set_pane_status(
                pane,
                PaneStatus::from_activity(class, AgentActivity::Idle, None),
            )
            .unwrap();
        app.agent_session_ids
            .insert(pane, "77777777-7777-4777-8777-777777777777".to_string());
        app.ui_settings.agent_tree_model_icons = true;
        (app, pane)
    }

    #[test]
    fn model_contexts_are_memoized_until_tree_identity_or_settings_change() {
        let (mut app, pane) = app_with_agent_pane(AgentClass::Claude);
        let (first, epoch) = app.model_contexts();
        assert_eq!(first.len(), 1);
        for _ in 0..1000 {
            let (again, again_epoch) = app.model_contexts();
            assert!(Arc::ptr_eq(&first, &again));
            assert_eq!(again_epoch, epoch);
            app.current_tree_models();
        }
        assert_eq!(
            app.session_models.context_rebuilds.get(),
            1,
            "1000 ticks/frames rebuilt the context map once (baseline: 1000 rebuilds)"
        );

        app.agent_session_ids
            .insert(pane, "88888888-8888-4888-8888-888888888888".to_string());
        let (changed, identity_epoch) = app.model_contexts();
        assert_eq!(
            changed[&pane].session_id,
            "88888888-8888-4888-8888-888888888888"
        );
        assert!(identity_epoch > epoch);

        let group = app.tree.get(pane).unwrap().parent.unwrap();
        let second = app
            .tree
            .add_pane(group, "second", PaneContentKind::Terminal)
            .unwrap();
        app.tree
            .set_pane_status(
                second,
                PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None),
            )
            .unwrap();
        app.agent_session_ids
            .insert(second, "99999999-9999-4999-8999-999999999999".to_string());
        let (grown, grown_epoch) = app.model_contexts();
        assert_eq!(grown.len(), 2);
        assert!(grown_epoch > identity_epoch);

        app.agent_session_ids.remove(&second);
        assert_eq!(app.model_contexts().0.len(), 1);

        app.ui_settings.agent_tree_model_icons = false;
        assert!(app.model_contexts().0.is_empty());
        app.ui_settings.agent_tree_model_icons = true;
        assert_eq!(app.model_contexts().0.len(), 1);
    }

    #[test]
    fn unchanged_codex_screens_are_not_copied_again() {
        let (mut app, pane) = app_with_agent_pane(AgentClass::Codex);
        let mut view = crate::terminal_view::TerminalView::new(24, 80);
        view.apply_replay("gpt-6-luna high \u{b7} ~/work".as_bytes(), 1, true);
        app.panes
            .insert(pane, crate::app::PaneRuntime::Terminal(Box::new(view)));
        let contexts = app.live_model_contexts();
        let mut now = Instant::now();
        let mut copies_per_minute = 0;
        for second in 0..60 {
            if app.session_models.codex_screen_scan_is_due(now) {
                let screens = app.live_codex_screens(&contexts);
                app.session_models.refresh_codex_screen_models(screens, now);
            }
            copies_per_minute = app.session_models.screen_copies.get();
            assert_eq!(
                app.current_tree_models().get(&pane).map(String::as_str),
                Some("gpt-6-luna"),
                "the retained model survives unchanged-screen scans (second {second})"
            );
            now += CODEX_SCREEN_REFRESH;
        }
        eprintln!(
            "codex screen contents() copies per minute, 1 unchanged pane: {copies_per_minute} (baseline 60)"
        );
        assert_eq!(copies_per_minute, 1);

        let Some(crate::app::PaneRuntime::Terminal(view)) = app.panes.get_mut(&pane) else {
            panic!("terminal pane");
        };
        view.apply_replay("\r\ngpt-6.1-sol high \u{b7} ~/work".as_bytes(), 2, true);
        let screens = app.live_codex_screens(&contexts);
        assert!(
            screens[&pane].contents.is_some(),
            "a changed screen is copied"
        );
        assert_eq!(app.session_models.screen_copies.get(), 2);
        assert!(app.session_models.refresh_codex_screen_models(screens, now));
        assert_eq!(
            app.current_tree_models().get(&pane).map(String::as_str),
            Some("gpt-6.1-sol")
        );
    }
}
