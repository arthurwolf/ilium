//! Owned, bounded local Codex database adapter for goal reads.
//!
//! No objective or provider response is logged. The caller must verify thread
//! ownership and fence completions against its pane generation.

#[cfg(target_os = "linux")]
use ilium_agent_session::goal_evidence::codex_database_snapshot;
use ilium_agent_session::goal_evidence::GoalLookup;
#[cfg(target_os = "linux")]
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const MAX_RESPONSE: usize = 8 * 1024 * 1024;
#[cfg(target_os = "linux")]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const QUEUE_CAPACITY: usize = 32;

struct Request {
    thread_id: String,
    process_id: u32,
    process_identity_inode: u64,
    identity_generation: u64,
    project: PathBuf,
    transcript_path: PathBuf,
    reply: oneshot::Sender<ProviderReply>,
}

pub(crate) struct ProviderReply {
    pub homes: Option<ilium_platform::process_info::AgentProviderHomes>,
    pub result: Option<ProviderGoalResult>,
    pub binding_valid: bool,
}

/// The retained objective remains charged until its consumer drops it.
pub(crate) struct ProviderGoalResult {
    pub lookup: GoalLookup,
    pub storage: ilium_execution::StorageAdmission,
}

/// One bounded queue for all Codex panes in this client.
pub(crate) struct CodexGoalService {
    requests: mpsc::Sender<Request>,
    worker: JoinHandle<()>,
    _storage: Arc<ilium_execution::StorageAdmission>,
}

impl CodexGoalService {
    pub(crate) fn start() -> Option<Self> {
        // Unsupported platforms cannot provide the process identity and sandbox
        // guarantees required for a provider read.
        if !Self::acquisition_is_qualified() {
            return None;
        }
        Self::start_worker()
    }

    fn start_worker() -> Option<Self> {
        tokio::runtime::Handle::try_current().ok()?;
        // Cover framing, JSON decoding, and temporary objective copies before
        // allowing the worker to accept provider output.
        let storage = Arc::new(
            crate::execution::process_quota()
                .reserve_external_storage(MAX_RESPONSE * 8)
                .ok()?,
        );
        let (requests, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let worker_storage = Arc::clone(&storage);
        let worker = tokio::spawn(async move {
            run(receiver, worker_storage).await;
        });
        Some(Self {
            requests,
            worker,
            _storage: storage,
        })
    }

    fn acquisition_is_qualified() -> bool {
        cfg!(all(target_os = "linux", target_pointer_width = "64"))
    }

    /// Queue admission failure is unavailable, not proof that no goal exists.
    pub(crate) fn try_get(
        &self,
        thread_id: String,
        process_id: u32,
        process_identity_inode: u64,
        identity_generation: u64,
        project: PathBuf,
        transcript_path: PathBuf,
    ) -> Option<oneshot::Receiver<ProviderReply>> {
        if thread_id.is_empty() || thread_id.len() > 128 {
            return None;
        }
        let (reply, receiver) = oneshot::channel();
        self.requests
            .try_send(Request {
                thread_id,
                process_id,
                process_identity_inode,
                identity_generation,
                project,
                transcript_path,
                reply,
            })
            .ok()?;
        Some(receiver)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.requests.is_closed()
    }
}

/// A thread ID is authoritative only when the same agent holds its verified
/// transcript under the provider home and project being queried. One merged
/// descriptor pass proves the opened rollout is held exclusively; the rollout
/// must still open to the same file after its metadata was verified.
fn verified_thread_binding(
    process_id: u32,
    codex_home: &Path,
    project: &Path,
    path: &Path,
    thread_id: &str,
    canonical: &Arc<ilium_agent_session::CanonicalPathMemo>,
) -> Option<ilium_platform::file_identity::FileIdentity> {
    use ilium_agent_session::{TranscriptLocator, TranscriptReadLimits};
    use ilium_core::AgentClass;
    let file = ilium_platform::secure_fs::open_regular_file_without_atime(path).ok()?;
    if !crate::session_goal_custody::holds_only_transcript(process_id, path, &file) {
        return None;
    }
    let locator = TranscriptLocator::new_bounded_memoized(
        codex_home,
        project,
        TranscriptReadLimits {
            line_bytes: 1024 * 1024,
            total_read_bytes: 16 * 1024 * 1024,
            scanned_entries: 4096,
            retained_path_bytes: 1024 * 1024,
        },
        Arc::clone(canonical),
    )
    .with_codex_home(codex_home)
    .without_access_time_updates();
    if locator
        .transcript_from_path(&AgentClass::Codex, path)
        .is_none_or(|transcript| transcript.session_id != thread_id)
    {
        return None;
    }
    let identity = ilium_platform::file_identity::identity(&file).ok()?;
    (rollout_identity(path) == Some(identity)).then_some(identity)
}

fn rollout_identity(path: &Path) -> Option<ilium_platform::file_identity::FileIdentity> {
    let file = ilium_platform::secure_fs::open_regular_file_without_atime(path).ok()?;
    ilium_platform::file_identity::identity(&file).ok()
}

/// One verified thread binding, reusable for its exact [`ProofKey`] until
/// [`crate::session_goal_custody::REPROVE_INTERVAL`] passes. See that module
/// for why reuse is sound; here a reuse additionally requires the rollout
/// path to still name the proven file.
///
/// [`ProofKey`]: crate::session_goal_custody::ProofKey
#[derive(Clone)]
struct BindingProof {
    key: crate::session_goal_custody::ProofKey,
    proven_at: Instant,
    homes: ilium_platform::process_info::AgentProviderHomes,
    rollout: ilium_platform::file_identity::FileIdentity,
    /// Watcher token for the rollout, retaken after each successful check so
    /// an idle rollout needs no system call at all.
    rollout_watch: crate::transcript_watch::WatchStamp,
    /// Canonical paths for this identity; kept across full re-proofs.
    canonical: Arc<ilium_agent_session::CanonicalPathMemo>,
}

impl BindingProof {
    /// The rollout path still names the proven file: the watcher saw no
    /// change, or it opens to the same device and inode.
    fn rollout_unchanged(&mut self) -> bool {
        if self.rollout_watch.unchanged() {
            return true;
        }
        let mut watch = crate::transcript_watch::WatchStamp::begin();
        watch.file(&self.key.transcript_path);
        if rollout_identity(&self.key.transcript_path) != Some(self.rollout) {
            return false;
        }
        self.rollout_watch = watch;
        true
    }
}

const MAX_BINDING_PROOFS: usize = 512;

/// Verified bindings by exact process identity, one per Codex pane.
#[derive(Default)]
struct BindingProofs {
    entries: std::sync::Mutex<
        std::collections::HashMap<crate::session_goal_custody::ProofKey, BindingProof>,
    >,
}

impl BindingProofs {
    /// The proof for `key` if it may be reused at `now`.
    fn reusable(
        &self,
        key: &crate::session_goal_custody::ProofKey,
        now: Instant,
    ) -> Option<BindingProof> {
        use crate::session_goal_custody::{proof_use, ProofUse};
        let entries = self.entries.lock().ok()?;
        let proof = entries.get(key)?;
        (proof_use(Some((&proof.key, proof.proven_at)), key, now) == ProofUse::Reuse)
            .then(|| proof.clone())
    }

    /// Canonical paths already resolved for this identity, even when its
    /// proof is too old to reuse.
    fn canonical_memo(
        &self,
        key: &crate::session_goal_custody::ProofKey,
    ) -> Arc<ilium_agent_session::CanonicalPathMemo> {
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(key).map(|proof| Arc::clone(&proof.canonical)))
            .unwrap_or_default()
    }

    fn store(&self, proof: BindingProof) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= MAX_BINDING_PROOFS && !entries.contains_key(&proof.key) {
            entries.clear();
        }
        entries.insert(proof.key.clone(), proof);
    }

    /// Keeps the rollout token a successful reuse refreshed.
    fn refresh(&self, proof: &BindingProof) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(stored) = entries.get_mut(&proof.key) {
                stored.rollout_watch = proof.rollout_watch.clone();
            }
        }
    }

    fn forget(&self, key: &crate::session_goal_custody::ProofKey) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(key);
        }
    }
}

/// Answer from a reusable proof: the same live process (pidfd plus pidfs
/// inode) and the same rollout file before and after the query. Skips the
/// environment read, the descriptor pass and the transcript metadata parse.
/// `None` means the proof no longer holds and a full proof must run.
fn read_with_proven_binding(
    proof: &mut BindingProof,
    query: impl FnOnce(&Path, &str) -> Option<GoalLookup>,
) -> Option<Option<GoalLookup>> {
    let process =
        ilium_platform::process_control::capture_pty_process(proof.key.process_id).ok()?;
    if process.pidfs_inode() != Some(proof.key.process_identity_inode) || !proof.rollout_unchanged()
    {
        return None;
    }
    let observation = query(&proof.homes.codex_home, &proof.key.session_id);
    if !ilium_platform::process_control::captured_process_is_current(&process).unwrap_or(false)
        || !proof.rollout_unchanged()
    {
        return None;
    }
    Some(observation)
}

impl Drop for CodexGoalService {
    fn drop(&mut self) {
        // Aborting drops the run loop and its handle on the goal reader. A
        // blocking query in progress keeps its own handle and storage
        // reservation until it completes; the last handle stops the reader
        // thread, which kills and reaps the persistent sandbox.
        self.worker.abort();
    }
}

/// Owner of the persistent sandboxed query worker; one per service, so it
/// lives exactly while Codex panes exist.
#[cfg(target_os = "linux")]
type GoalReader = ilium_platform::codex_goal_reader::CodexGoalReader;
#[cfg(not(target_os = "linux"))]
type GoalReader = ();

#[cfg(target_os = "linux")]
fn start_goal_reader() -> Option<Arc<GoalReader>> {
    GoalReader::start().ok().map(Arc::new)
}
#[cfg(not(target_os = "linux"))]
fn start_goal_reader() -> Option<Arc<GoalReader>> {
    None
}

#[cfg(target_os = "linux")]
type DatabaseFingerprint = ilium_platform::codex_goal_sandbox::GoalDatabaseFingerprint;
#[cfg(not(target_os = "linux"))]
type DatabaseFingerprint = ();

#[cfg(target_os = "linux")]
fn capture_fingerprint(codex_home: &Path) -> Option<DatabaseFingerprint> {
    DatabaseFingerprint::capture(codex_home).ok()
}
#[cfg(not(target_os = "linux"))]
fn capture_fingerprint(_codex_home: &Path) -> Option<DatabaseFingerprint> {
    None
}

const MAX_CACHED_ENTRIES: usize = 512;
const MAX_CACHED_OBJECTIVE_BYTES: usize = 64 * 1024;

/// Last sandboxed answer per (provider home, thread), valid while the goal
/// database and WAL metadata are unchanged. Identity fencing stays with the
/// caller: it proves the thread binding (fully, or by reusing a fresh
/// [`BindingProof`] for the same live process and rollout) around every use.
pub(crate) struct GoalReadCache<F> {
    entries: std::sync::Mutex<std::collections::HashMap<(PathBuf, String), (F, GoalLookup)>>,
}

impl<F> Default for GoalReadCache<F> {
    fn default() -> Self {
        Self {
            entries: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl<F: Copy + PartialEq> GoalReadCache<F> {
    /// Reuse the cached lookup when `capture` shows unchanged metadata,
    /// otherwise run `read`. The fingerprint is taken before the read and
    /// stored only if it is still current afterwards, so a write racing the
    /// read is never hidden. Any metadata error always performs a real read.
    fn read(
        &self,
        home: &Path,
        thread_id: &str,
        capture: impl Fn(&Path) -> Option<F>,
        read: impl FnOnce() -> Option<GoalLookup>,
    ) -> Option<GoalLookup> {
        let key = (home.to_path_buf(), thread_id.to_string());
        let before = capture(home);
        if let Some(before) = before {
            let entries = self.entries.lock().ok()?;
            if let Some((cached, lookup)) = entries.get(&key) {
                if *cached == before {
                    return Some(lookup.clone());
                }
            }
        }
        let result = read();
        let Ok(mut entries) = self.entries.lock() else {
            return result;
        };
        match (before, &result) {
            (Some(before), Some(lookup)) if capture(home) == Some(before) && cacheable(lookup) => {
                if entries.len() >= MAX_CACHED_ENTRIES && !entries.contains_key(&key) {
                    entries.clear();
                }
                entries.insert(key, (before, lookup.clone()));
            }
            _ => {
                entries.remove(&key);
            }
        }
        result
    }
}

fn cacheable(lookup: &GoalLookup) -> bool {
    match lookup {
        GoalLookup::Absent => true,
        GoalLookup::Present { objective, .. } => objective.len() <= MAX_CACHED_OBJECTIVE_BYTES,
    }
}

/// Query the persistent worker when the reader is running, otherwise start a
/// one-shot sandbox for this query alone. Both validate the same snapshot.
#[cfg(target_os = "linux")]
fn read_sandboxed_goal(
    reader: Option<&GoalReader>,
    codex_home: &std::path::Path,
    thread_id: &str,
) -> Option<GoalLookup> {
    let request = serde_json::to_vec(&json!({"thread_id": thread_id})).ok()?;
    let bytes = match reader {
        Some(reader) => reader.query(codex_home, &request, REQUEST_TIMEOUT).ok()?,
        None => ilium_platform::codex_goal_sandbox::CodexGoalSandbox::spawn(codex_home)
            .ok()?
            .query(&request, REQUEST_TIMEOUT)
            .ok()?,
    };
    let snapshot = serde_json::from_slice(&bytes).ok()?;
    codex_database_snapshot(thread_id, &snapshot)
}

#[cfg(not(target_os = "linux"))]
fn read_sandboxed_goal(
    _reader: Option<&GoalReader>,
    _codex_home: &std::path::Path,
    _thread_id: &str,
) -> Option<GoalLookup> {
    None
}

/// Match the server's process identity inode and keep that process alive across
/// provider-home inspection and the read. Transcript/home binding is separate.
fn read_for_current_process(
    process_id: u32,
    process_identity_inode: u64,
    thread_id: &str,
    query: impl FnOnce(&std::path::Path, &str) -> Option<GoalLookup>,
) -> Option<(
    ilium_platform::process_info::AgentProviderHomes,
    Option<GoalLookup>,
)> {
    let process = ilium_platform::process_control::capture_pty_process(process_id).ok()?;
    if process.pidfs_inode() != Some(process_identity_inode) {
        return None;
    }
    let homes = ilium_platform::process_info::agent_provider_homes(process_id)?;
    let observation = query(&homes.codex_home, thread_id);
    if ilium_platform::process_info::agent_provider_homes(process_id).as_ref() != Some(&homes)
        || !ilium_platform::process_control::captured_process_is_current(&process).unwrap_or(false)
    {
        return None;
    }
    Some((homes, observation))
}

async fn run(
    mut requests: mpsc::Receiver<Request>,
    storage: Arc<ilium_execution::StorageAdmission>,
) {
    let cache = Arc::new(GoalReadCache::<DatabaseFingerprint>::default());
    let proofs = Arc::new(BindingProofs::default());
    // Started with the service and stopped with it (see `Drop` above).
    let reader = start_goal_reader();
    while let Some(request) = requests.recv().await {
        if request.reply.is_closed() {
            continue;
        }
        let key = crate::session_goal_custody::ProofKey {
            process_id: request.process_id,
            process_identity_inode: request.process_identity_inode,
            identity_generation: request.identity_generation,
            session_id: request.thread_id,
            project: request.project,
            transcript_path: request.transcript_path,
        };
        let worker_storage = Arc::clone(&storage);
        let cache = Arc::clone(&cache);
        let proofs = Arc::clone(&proofs);
        let reader = reader.clone();
        let reply = tokio::task::spawn_blocking(move || {
            // The reservation follows the owned blocking task on cancellation.
            let _storage = worker_storage;
            let query = |home: &Path, thread: &str| {
                cache.read(home, thread, capture_fingerprint, || {
                    read_sandboxed_goal(reader.as_deref(), home, thread)
                })
            };
            let (homes, observation, binding_valid) =
                match proofs.reusable(&key, Instant::now()).and_then(|mut proof| {
                    let observation = read_with_proven_binding(&mut proof, query)?;
                    proofs.refresh(&proof);
                    Some((proof.homes, observation))
                }) {
                    Some((homes, observation)) => (Some(homes), observation, true),
                    None => prove_and_read(&key, &proofs, query),
                };
            let retained = observation.and_then(|lookup| {
                let bytes = match &lookup {
                    GoalLookup::Absent => 256,
                    GoalLookup::Present { objective, .. } => {
                        objective.capacity().saturating_mul(3).saturating_add(256)
                    }
                };
                let storage = crate::execution::process_quota()
                    .reserve_external_storage(bytes)
                    .ok()?;
                Some(ProviderGoalResult { lookup, storage })
            });
            ProviderReply {
                homes,
                result: retained,
                binding_valid,
            }
        })
        .await;
        if let Ok(reply) = reply {
            let _ = request.reply.send(reply);
        }
    }
}

/// The full proof: process identity, start environment, and the thread
/// binding verified before and after the query. A success is stored as a
/// reusable [`BindingProof`]; any failure forgets the previous one.
fn prove_and_read(
    key: &crate::session_goal_custody::ProofKey,
    proofs: &BindingProofs,
    query: impl FnOnce(&Path, &str) -> Option<GoalLookup>,
) -> (
    Option<ilium_platform::process_info::AgentProviderHomes>,
    Option<GoalLookup>,
    bool,
) {
    let canonical = proofs.canonical_memo(key);
    let proven_at = Instant::now();
    // Taken before the binding is verified, so any later rollout change is
    // reported to the first reuse.
    let mut rollout_watch = crate::transcript_watch::WatchStamp::begin();
    rollout_watch.file(&key.transcript_path);
    let mut proven_rollout = None;
    let Some((homes, observation)) = read_for_current_process(
        key.process_id,
        key.process_identity_inode,
        &key.session_id,
        |home, thread| {
            let binding = |thread: &str| {
                verified_thread_binding(
                    key.process_id,
                    home,
                    &key.project,
                    &key.transcript_path,
                    thread,
                    &canonical,
                )
            };
            let identity = binding(thread)?;
            let result = query(home, thread);
            if binding(thread) != Some(identity) {
                return None;
            }
            proven_rollout = Some(identity);
            result
        },
    ) else {
        proofs.forget(key);
        return (None, None, false);
    };
    let binding_valid = proven_rollout.is_some();
    match proven_rollout {
        Some(rollout) => proofs.store(BindingProof {
            key: key.clone(),
            proven_at,
            homes: homes.clone(),
            rollout,
            rollout_watch,
            canonical,
        }),
        None => proofs.forget(key),
    }
    let observation = binding_valid.then_some(observation).flatten();
    (Some(homes), observation, binding_valid)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::process::Stdio;

    #[test]
    fn unavailable_process_identity_never_queries_provider() {
        let mut queried = false;
        let result = read_for_current_process(std::process::id(), 0, "synthetic-thread", |_, _| {
            queried = true;
            Some(GoalLookup::Absent)
        });
        assert!(result.is_none());
        assert!(!queried);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_thread_requires_matching_open_transcript_and_project() {
        use std::io::{BufRead, BufReader};
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("codex");
        let project = root.path().join("project");
        let sessions = home.join("sessions/2026/10/29");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir(&project).unwrap();
        let thread = "00000000-0000-4000-8000-000000000001";
        let transcript = sessions.join(format!("rollout-2026-10-29T00-00-00-{thread}.jsonl"));
        let metadata = serde_json::json!({"type":"session_meta", "payload":{"id":thread, "cwd":project.to_string_lossy()}});
        std::fs::write(&transcript, format!("{metadata}\n")).unwrap();
        let mut child = std::process::Command::new("python3")
            .args([
                "-u",
                "-c",
                "import sys; f=open(sys.argv[1]); print('ready', flush=True); sys.stdin.read()",
            ])
            .arg(&transcript)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        let canonical = Arc::default();
        assert!(verified_thread_binding(
            child.id(),
            &home,
            &project,
            &transcript,
            thread,
            &canonical
        )
        .is_some());
        assert!(verified_thread_binding(
            child.id(),
            &home,
            root.path(),
            &transcript,
            thread,
            &canonical
        )
        .is_none());
        assert!(verified_thread_binding(
            child.id(),
            &home,
            &project,
            &transcript,
            "different-thread",
            &canonical
        )
        .is_none());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codex_process_exit_during_query_discards_result() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .env("HOME", "/")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .spawn()
            .expect("spawn owned process");
        let mut queried = false;
        // A pidfs inode is comparable only while a process handle remains open.
        let process = ilium_platform::process_control::capture_pty_process(child.id()).unwrap();
        let Some(birth) = process.pidfs_inode() else {
            child.kill().expect("stop owned process");
            child.wait().expect("reap owned process");
            return;
        };
        let rejected = read_for_current_process(
            child.id(),
            birth.wrapping_add(1),
            "synthetic-thread",
            |_, _| {
                queried = true;
                Some(GoalLookup::Absent)
            },
        );
        assert!(rejected.is_none());
        assert!(
            !queried,
            "a different process birth must not reach the provider"
        );
        let observation =
            read_for_current_process(child.id(), birth, "synthetic-thread", |_, _| {
                queried = true;
                child.kill().expect("stop owned process");
                child.wait().expect("reap owned process");
                Some(GoalLookup::Absent)
            });
        assert!(queried, "the provider query must have been reached");
        assert!(observation.is_none());
    }

    #[cfg(target_os = "linux")]
    fn proof_for(
        key: crate::session_goal_custody::ProofKey,
        proven_at: Instant,
        rollout: ilium_platform::file_identity::FileIdentity,
    ) -> BindingProof {
        BindingProof {
            key,
            proven_at,
            homes: ilium_platform::process_info::AgentProviderHomes {
                home: "/h".into(),
                claude_config: "/h/.claude".into(),
                codex_home: "/h/.codex".into(),
            },
            rollout,
            rollout_watch: crate::transcript_watch::WatchStamp::with_handle(None),
            canonical: Arc::default(),
        }
    }

    #[cfg(target_os = "linux")]
    fn proof_key(
        process_id: u32,
        inode: u64,
        rollout: &Path,
    ) -> crate::session_goal_custody::ProofKey {
        crate::session_goal_custody::ProofKey {
            process_id,
            process_identity_inode: inode,
            identity_generation: 1,
            session_id: "00000000-0000-4000-8000-000000000001".into(),
            project: "/project".into(),
            transcript_path: rollout.to_path_buf(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn binding_proofs_hit_only_for_the_same_identity_within_the_interval() {
        let directory = tempfile::tempdir().unwrap();
        let rollout = directory.path().join("rollout.jsonl");
        std::fs::write(&rollout, b"{}\n").unwrap();
        let identity = rollout_identity(&rollout).unwrap();
        let proofs = BindingProofs::default();
        let start = Instant::now();
        let key = proof_key(42, 7, &rollout);
        assert!(proofs.reusable(&key, start).is_none(), "cold cache misses");
        proofs.store(proof_for(key.clone(), start, identity));
        assert!(proofs
            .reusable(&key, start + std::time::Duration::from_secs(3))
            .is_some());
        // A session switch, process replacement or generation bump misses.
        let mut switched = key.clone();
        switched.session_id = "00000000-0000-4000-8000-000000000002".into();
        assert!(proofs.reusable(&switched, start).is_none());
        let mut replaced = key.clone();
        replaced.process_identity_inode += 1;
        assert!(proofs.reusable(&replaced, start).is_none());
        let mut renewed = key.clone();
        renewed.identity_generation += 1;
        assert!(proofs.reusable(&renewed, start).is_none());
        // The proof expires at the re-proof interval but keeps its memo.
        let memo = proofs.canonical_memo(&key);
        assert!(proofs
            .reusable(&key, start + crate::session_goal_custody::REPROVE_INTERVAL)
            .is_none());
        assert!(Arc::ptr_eq(&memo, &proofs.canonical_memo(&key)));
        proofs.forget(&key);
        assert!(proofs.reusable(&key, start).is_none());
        assert!(!Arc::ptr_eq(&memo, &proofs.canonical_memo(&key)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reused_binding_rejects_a_replaced_rollout_or_process() {
        let directory = tempfile::tempdir().unwrap();
        let rollout = directory.path().join("rollout.jsonl");
        std::fs::write(&rollout, b"{}\n").unwrap();
        let identity = rollout_identity(&rollout).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn owned process");
        let Some(inode) = ilium_platform::process_control::capture_pty_process(child.id())
            .unwrap()
            .pidfs_inode()
        else {
            child.kill().expect("stop owned process");
            child.wait().expect("reap owned process");
            return;
        };
        let mut queries = 0;
        let mut proof = proof_for(
            proof_key(child.id(), inode, &rollout),
            Instant::now(),
            identity,
        );
        let observation = read_with_proven_binding(&mut proof, |home, _| {
            queries += 1;
            assert_eq!(home, Path::new("/h/.codex"));
            Some(GoalLookup::Absent)
        });
        assert!(matches!(observation, Some(Some(GoalLookup::Absent))));
        let mut other_process = proof_for(
            proof_key(child.id(), inode.wrapping_add(1), &rollout),
            Instant::now(),
            identity,
        );
        assert!(read_with_proven_binding(&mut other_process, |_, _| {
            queries += 1;
            None
        })
        .is_none());
        std::fs::rename(&rollout, directory.path().join("old.jsonl")).unwrap();
        std::fs::write(&rollout, b"{}\n").unwrap();
        assert!(read_with_proven_binding(&mut proof, |_, _| {
            queries += 1;
            None
        })
        .is_none());
        assert_eq!(queries, 1, "a failed reuse never reaches the provider");
        child.kill().expect("stop owned process");
        child.wait().expect("reap owned process");
        assert!(read_with_proven_binding(&mut proof, |_, _| None).is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn synthetic_codex_goal_is_read_without_changing_provider_database() {
        use std::io::{BufRead, BufReader};
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let codex_home = home.join("codex");
        std::fs::create_dir(&codex_home).unwrap();
        let script = r#"
import json, os, sqlite3, sys
home = os.environ['CODEX_HOME']
thread_id = '00000000-0000-4000-8000-000000000001'
session_dir = os.path.join(home, 'sessions', '2026', '10', '29')
os.makedirs(session_dir)
rollout = os.path.join(session_dir, 'rollout-2026-10-29T00-00-00-' + thread_id + '.jsonl')
transcript = open(rollout, 'w+')
transcript.write(json.dumps({'type':'session_meta', 'payload':{'id':thread_id, 'cwd':os.environ['HOME']}}) + '\n')
transcript.flush()
db = sqlite3.connect(os.path.join(home, 'goals_1.sqlite'))
db.execute('pragma journal_mode=wal')
db.execute('create table _sqlx_migrations (version bigint primary key, description text not null, installed_on timestamp not null default current_timestamp, success boolean not null, checksum blob not null, execution_time bigint not null)')
for version, description, checksum in [(1, 'thread goals', '8CE6280244A0B4B39C7C37C7F67AFF1670EC963D2401CDF2ABCFEA9904102DB6CD99B7BEDF366267791A45EB12F17713'), (2, 'thread goal continuation deferrals', 'F3FF7DE2FD89914820BEF371081E885FD17DF18A6FBDC432399A83255A8A01AA32FB7EEA5E4DE21A17BDA3DA16C49584')]:
    db.execute('insert into _sqlx_migrations (version, description, success, checksum, execution_time) values (?, ?, 1, ?, 0)', (version, description, bytes.fromhex(checksum)))
db.execute("create table thread_goals (thread_id text primary key not null, goal_id text not null, objective text not null, status text not null check(status in ('active', 'paused', 'blocked', 'usage_limited', 'budget_limited', 'complete')), token_budget integer, tokens_used integer not null default 0, time_used_seconds integer not null default 0, created_at_ms integer not null, updated_at_ms integer not null)")
db.execute('insert into thread_goals (thread_id, goal_id, objective, status, created_at_ms, updated_at_ms) values (?, ?, ?, ?, ?, ?)', (thread_id, 'synthetic-goal', 'synthetic objective', 'paused', 1, 1))
db.commit()
print('ready', flush=True)
sys.stdin.read()
"#;
        let mut provider = std::process::Command::new("python3")
            .args(["-u", "-c", script])
            .current_dir(home)
            .env("HOME", home)
            .env("CODEX_HOME", &codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = provider.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        let paths = ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"];
        let before: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(codex_home.join(path)).unwrap())
            .collect();
        let before_times: Vec<_> = paths
            .iter()
            .map(|path| {
                let metadata = std::fs::metadata(codex_home.join(path)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        let service = CodexGoalService::start_worker().expect("isolated Codex goal test worker");
        let Some(birth) = ilium_platform::process_control::capture_pty_process(provider.id())
            .unwrap()
            .pidfs_inode()
        else {
            drop(provider.stdin.take());
            provider.wait().expect("reap owned provider");
            return;
        };
        let transcript_path = codex_home.join("sessions/2026/10/29/rollout-2026-10-29T00-00-00-00000000-0000-4000-8000-000000000001.jsonl");
        let receiver = service
            .try_get(
                "00000000-0000-4000-8000-000000000001".into(),
                provider.id(),
                birth,
                1,
                home.to_path_buf(),
                transcript_path.clone(),
            )
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap();
        assert!(reply.binding_valid);
        let lookup = reply.result.unwrap().lookup;
        assert!(
            matches!(lookup, GoalLookup::Present { phase: ilium_agent_session::goal_evidence::GoalPhase::Paused, objective } if objective == "synthetic objective")
        );
        // The second request reuses the verified binding (same identity, same
        // rollout, unchanged database) and must answer exactly as the first;
        // a renewed identity generation runs the full proof again.
        for generation in [1, 2] {
            let receiver = service
                .try_get(
                    "00000000-0000-4000-8000-000000000001".into(),
                    provider.id(),
                    birth,
                    generation,
                    home.to_path_buf(),
                    transcript_path.clone(),
                )
                .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(10), receiver)
                .await
                .unwrap()
                .unwrap();
            assert!(reply.binding_valid);
            assert!(reply.homes.is_some());
            assert!(matches!(
                reply.result.unwrap().lookup,
                GoalLookup::Present { objective, .. } if objective == "synthetic objective"
            ));
        }
        let after_times: Vec<_> = paths
            .iter()
            .map(|path| {
                let metadata = std::fs::metadata(codex_home.join(path)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        let after: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(codex_home.join(path)).unwrap())
            .collect();
        assert_eq!(before, after);
        assert_eq!(before_times, after_times);
        drop(provider.stdin.take());
        assert!(provider.wait().unwrap().success());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandbox_adapter_reads_synthetic_goal_without_changing_database() {
        use std::io::{BufRead, BufReader};
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let codex_home = home.join("codex");
        std::fs::create_dir(&codex_home).unwrap();
        let script = r#"
import json, os, sqlite3, sys
home = os.environ['CODEX_HOME']
thread_id = '00000000-0000-4000-8000-000000000001'
session_dir = os.path.join(home, 'sessions', '2026', '10', '29')
os.makedirs(session_dir)
rollout = os.path.join(session_dir, 'rollout-2026-10-29T00-00-00-' + thread_id + '.jsonl')
transcript = open(rollout, 'w+')
transcript.write(json.dumps({'type':'session_meta', 'payload':{'id':thread_id, 'cwd':os.environ['HOME']}}) + '\n')
transcript.flush()
db = sqlite3.connect(os.path.join(home, 'goals_1.sqlite'))
db.execute('pragma journal_mode=wal')
db.execute('create table _sqlx_migrations (version bigint primary key, description text not null, installed_on timestamp not null default current_timestamp, success boolean not null, checksum blob not null, execution_time bigint not null)')
for version, description, checksum in [(1, 'thread goals', '8CE6280244A0B4B39C7C37C7F67AFF1670EC963D2401CDF2ABCFEA9904102DB6CD99B7BEDF366267791A45EB12F17713'), (2, 'thread goal continuation deferrals', 'F3FF7DE2FD89914820BEF371081E885FD17DF18A6FBDC432399A83255A8A01AA32FB7EEA5E4DE21A17BDA3DA16C49584')]:
    db.execute('insert into _sqlx_migrations (version, description, success, checksum, execution_time) values (?, ?, 1, ?, 0)', (version, description, bytes.fromhex(checksum)))
db.execute("create table thread_goals (thread_id text primary key not null, goal_id text not null, objective text not null, status text not null check(status in ('active', 'paused', 'blocked', 'usage_limited', 'budget_limited', 'complete')), token_budget integer, tokens_used integer not null default 0, time_used_seconds integer not null default 0, created_at_ms integer not null, updated_at_ms integer not null)")
db.execute('insert into thread_goals (thread_id, goal_id, objective, status, created_at_ms, updated_at_ms) values (?, ?, ?, ?, ?, ?)', (thread_id, 'synthetic-goal', 'synthetic objective', 'paused', 1, 1))
db.commit()
print('ready', flush=True)
sys.stdin.read()
"#;
        let mut provider = std::process::Command::new("python3")
            .args(["-u", "-c", script])
            .current_dir(home)
            .env("HOME", home)
            .env("CODEX_HOME", &codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = provider.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        let paths = ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"];
        let before: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(codex_home.join(path)).unwrap())
            .collect();
        let before_times: Vec<_> = paths
            .iter()
            .map(|path| {
                let metadata = std::fs::metadata(codex_home.join(path)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        // One-shot fallback, then the persistent reader twice on one sandbox.
        let reader = start_goal_reader().expect("goal reader thread");
        for reader in [None, Some(&*reader), Some(&*reader)] {
            let lookup =
                read_sandboxed_goal(reader, &codex_home, "00000000-0000-4000-8000-000000000001")
                    .unwrap();
            assert!(
                matches!(lookup, GoalLookup::Present { phase: ilium_agent_session::goal_evidence::GoalPhase::Paused, objective } if objective == "synthetic objective")
            );
        }
        assert_eq!(reader.spawn_count(), 1);
        drop(reader);
        let after_times: Vec<_> = paths
            .iter()
            .map(|path| {
                let metadata = std::fs::metadata(codex_home.join(path)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        let after: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(codex_home.join(path)).unwrap())
            .collect();
        assert_eq!(before, after);
        assert_eq!(before_times, after_times);
        drop(provider.stdin.take());
        assert!(provider.wait().unwrap().success());
    }

    fn present(text: &str) -> GoalLookup {
        GoalLookup::Present {
            phase: ilium_agent_session::goal_evidence::GoalPhase::Paused,
            objective: text.into(),
        }
    }

    #[test]
    fn unchanged_database_reuses_the_cached_goal_without_a_read() {
        let cache = GoalReadCache::<u64>::default();
        let home = Path::new("/h");
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(present("a"))
        };
        for _ in 0..5 {
            assert!(cache.read(home, "t", |_| Some(1), read).is_some());
        }
        assert_eq!(reads.get(), 1);
        // Changed database or WAL (any fingerprint component) forces a read.
        cache.read(home, "t", |_| Some(2), read);
        assert_eq!(reads.get(), 2);
        // A different thread or provider home is a different key.
        cache.read(home, "u", |_| Some(2), read);
        cache.read(Path::new("/g"), "t", |_| Some(2), read);
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn metadata_error_always_performs_a_real_read_and_drops_the_cache() {
        let cache = GoalReadCache::<u64>::default();
        let home = Path::new("/h");
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(GoalLookup::Absent)
        };
        cache.read(home, "t", |_| Some(1), read);
        cache.read(home, "t", |_| None, read);
        cache.read(home, "t", |_| None, read);
        assert_eq!(reads.get(), 3);
        cache.read(home, "t", |_| Some(1), read);
        assert_eq!(reads.get(), 4, "error evicted the stale entry");
    }

    #[test]
    fn write_racing_the_read_is_not_cached() {
        let cache = GoalReadCache::<u64>::default();
        let home = Path::new("/h");
        let calls = std::cell::Cell::new(0);
        // Fingerprint differs between the pre-read and post-read capture.
        let capture = |_: &Path| {
            calls.set(calls.get() + 1);
            Some(calls.get())
        };
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(GoalLookup::Absent)
        };
        cache.read(home, "t", capture, read);
        cache.read(home, "t", |_| Some(2), read);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn failed_read_is_never_cached() {
        let cache = GoalReadCache::<u64>::default();
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            None
        };
        cache.read(Path::new("/h"), "t", |_| Some(1), read);
        cache.read(Path::new("/h"), "t", |_| Some(1), read);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn reader_requires_the_supported_process_identity_platform() {
        assert_eq!(
            CodexGoalService::acquisition_is_qualified(),
            cfg!(all(target_os = "linux", target_pointer_width = "64"))
        );
    }
}
