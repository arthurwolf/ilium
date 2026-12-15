//! Long-lived owner of the persistent sandboxed Codex goal workers.
//!
//! One thread keeps at most one [`PersistentCodexGoalSandbox`] per provider
//! home and answers queries over a channel. The worker is started lazily on
//! the first query, reused for every later one, restarted when it exits,
//! times out, or its pinned database files change, and stopped when idle for
//! a long time or when the reader is dropped.
//!
//! A dedicated thread is required, not a convenience: `bwrap --die-with-parent`
//! ties the sandbox's life to the *thread* that started it, so a worker started
//! from a short-lived blocking-pool thread would be killed when that thread
//! retires. Identity proofs and result validation stay with the caller.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::codex_goal_sandbox::{
    CodexGoalSandbox, PersistentCodexGoalSandbox, PersistentQueryError,
};

/// Distinct provider homes served at once; the least recently used worker is
/// stopped beyond this.
const MAX_WORKERS: usize = 4;
/// A worker unused this long is stopped (its panes have gone or changed home).
const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How often the thread wakes without work to reap exited or idle workers.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);

/// A query worker the pool can start, query and check. The production
/// implementation is the persistent sandbox; tests substitute a fake.
pub(crate) trait GoalQueryWorker: Sized {
    fn spawn(provider_home: &Path) -> io::Result<Self>;
    fn query(
        self,
        request: &[u8],
        timeout: Duration,
    ) -> (Result<Vec<u8>, PersistentQueryError>, Option<Self>);
    fn is_running(&mut self) -> bool;
}

impl GoalQueryWorker for PersistentCodexGoalSandbox {
    fn spawn(provider_home: &Path) -> io::Result<Self> {
        CodexGoalSandbox::spawn_persistent(provider_home)
    }

    fn query(
        self,
        request: &[u8],
        timeout: Duration,
    ) -> (Result<Vec<u8>, PersistentQueryError>, Option<Self>) {
        PersistentCodexGoalSandbox::query(self, request, timeout)
    }

    fn is_running(&mut self) -> bool {
        PersistentCodexGoalSandbox::is_running(self)
    }
}

struct PooledWorker<W> {
    provider_home: PathBuf,
    worker: W,
    last_used: Instant,
}

/// Worker selection, restart and retirement, without threads or processes of
/// its own so the policy is unit-testable.
pub(crate) struct WorkerPool<W> {
    workers: Vec<PooledWorker<W>>,
    spawns: Arc<AtomicU64>,
}

impl<W: GoalQueryWorker> WorkerPool<W> {
    pub(crate) fn new(spawns: Arc<AtomicU64>) -> Self {
        Self {
            workers: Vec::new(),
            spawns,
        }
    }

    /// Answer one request, retrying once on a new worker when the previous one
    /// had exited or was discarded for a reason other than its deadline (for
    /// example a WAL file recreated while it was idle). A timeout is not
    /// retried: the next query starts a new worker.
    pub(crate) fn query(
        &mut self,
        provider_home: &Path,
        request: &[u8],
        timeout: Duration,
        now: Instant,
    ) -> io::Result<Vec<u8>> {
        let mut retried = false;
        loop {
            let worker = match self.take(provider_home) {
                Some(worker) => worker,
                None => {
                    self.spawns.fetch_add(1, Ordering::Relaxed);
                    W::spawn(provider_home)?
                }
            };
            let (result, returned) = worker.query(request, timeout);
            let discarded = returned.is_none();
            if let Some(worker) = returned {
                self.put(provider_home, worker, now);
            }
            let error = match result {
                Ok(bytes) => return Ok(bytes),
                Err(error) => error,
            };
            let retryable = match &error {
                PersistentQueryError::WorkerExited => true,
                PersistentQueryError::Failed(failure) => {
                    discarded && failure.kind() != io::ErrorKind::TimedOut
                }
                PersistentQueryError::Refused => false,
            };
            if retried || !retryable {
                return Err(error.into_io_error());
            }
            retried = true;
        }
    }

    /// Stop workers that exited on their own or have been idle too long.
    pub(crate) fn retire(&mut self, now: Instant) {
        self.workers.retain_mut(|pooled| {
            now.saturating_duration_since(pooled.last_used) < IDLE_LIMIT
                && pooled.worker.is_running()
        });
    }

    fn take(&mut self, provider_home: &Path) -> Option<W> {
        let index = self
            .workers
            .iter()
            .position(|pooled| pooled.provider_home == provider_home)?;
        Some(self.workers.swap_remove(index).worker)
    }

    fn put(&mut self, provider_home: &Path, worker: W, now: Instant) {
        if self.workers.len() >= MAX_WORKERS {
            if let Some(oldest) = self
                .workers
                .iter()
                .enumerate()
                .min_by_key(|(_, pooled)| pooled.last_used)
                .map(|(index, _)| index)
            {
                self.workers.swap_remove(oldest);
            }
        }
        self.workers.push(PooledWorker {
            provider_home: provider_home.to_path_buf(),
            worker,
            last_used: now,
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.workers.len()
    }
}

struct Job {
    provider_home: PathBuf,
    request: Vec<u8>,
    timeout: Duration,
    reply: mpsc::SyncSender<io::Result<Vec<u8>>>,
}

/// Owns the reader thread and, through it, every persistent worker. Dropping
/// the reader stops the thread, which kills and reaps its workers.
pub struct CodexGoalReader {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    spawns: Arc<AtomicU64>,
}

impl CodexGoalReader {
    pub fn start() -> io::Result<Self> {
        Self::start_with::<PersistentCodexGoalSandbox>()
    }

    fn start_with<W: GoalQueryWorker + 'static>() -> io::Result<Self> {
        let (jobs, receiver) = mpsc::channel();
        let spawns = Arc::new(AtomicU64::new(0));
        let pool_spawns = Arc::clone(&spawns);
        let thread = std::thread::Builder::new()
            .name("ilium-codex-goal".into())
            .spawn(move || serve(receiver, WorkerPool::<W>::new(pool_spawns)))?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            spawns,
        })
    }

    /// Blocking query; the worker enforces `timeout`. Jobs are served one at
    /// a time in arrival order.
    pub fn query(
        &self,
        provider_home: &Path,
        request: &[u8],
        timeout: Duration,
    ) -> io::Result<Vec<u8>> {
        let stopped = || io::Error::other("goal reader stopped");
        let (reply, receiver) = mpsc::sync_channel(1);
        self.jobs
            .as_ref()
            .ok_or_else(stopped)?
            .send(Job {
                provider_home: provider_home.to_path_buf(),
                request: request.to_vec(),
                timeout,
                reply,
            })
            .map_err(|_| stopped())?;
        receiver.recv().map_err(|_| stopped())?
    }

    /// Sandboxes started so far (measurement and test hook).
    pub fn spawn_count(&self) -> u64 {
        self.spawns.load(Ordering::Relaxed)
    }
}

impl Drop for CodexGoalReader {
    fn drop(&mut self) {
        // Closing the channel wakes the idle thread at once; a query in
        // progress ends at its own deadline.
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve<W: GoalQueryWorker>(jobs: mpsc::Receiver<Job>, mut pool: WorkerPool<W>) {
    loop {
        match jobs.recv_timeout(MAINTENANCE_INTERVAL) {
            Ok(job) => {
                let result = pool.query(
                    &job.provider_home,
                    &job.request,
                    job.timeout,
                    Instant::now(),
                );
                let _ = job.reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        pool.retire(Instant::now());
    }
    // Dropping the pool kills and reaps every worker.
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Scripted outcome of one fake query.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Answer,
        Refuse,
        Exited,
        StaleFiles,
        Timeout,
    }

    thread_local! {
        static SCRIPT: RefCell<VecDeque<Step>> = const { RefCell::new(VecDeque::new()) };
        static RUNNING: RefCell<bool> = const { RefCell::new(true) };
    }

    struct FakeWorker {
        provider_home: PathBuf,
    }

    impl GoalQueryWorker for FakeWorker {
        fn spawn(provider_home: &Path) -> io::Result<Self> {
            Ok(Self {
                provider_home: provider_home.to_path_buf(),
            })
        }

        fn query(
            self,
            request: &[u8],
            _timeout: Duration,
        ) -> (Result<Vec<u8>, PersistentQueryError>, Option<Self>) {
            let step = SCRIPT.with(|script| script.borrow_mut().pop_front());
            match step.unwrap_or(Step::Answer) {
                Step::Answer => {
                    let mut answer = self
                        .provider_home
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes();
                    answer.extend_from_slice(request);
                    (Ok(answer), Some(self))
                }
                Step::Refuse => (Err(PersistentQueryError::Refused), Some(self)),
                Step::Exited => (Err(PersistentQueryError::WorkerExited), None),
                Step::StaleFiles => (
                    Err(PersistentQueryError::Failed(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "provider directory was invalidated",
                    ))),
                    None,
                ),
                Step::Timeout => (
                    Err(PersistentQueryError::Failed(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "goal query timed out",
                    ))),
                    None,
                ),
            }
        }

        fn is_running(&mut self) -> bool {
            RUNNING.with(|running| *running.borrow())
        }
    }

    fn script(steps: &[Step]) {
        SCRIPT.with(|script| *script.borrow_mut() = steps.iter().copied().collect());
    }

    fn pool() -> (WorkerPool<FakeWorker>, Arc<AtomicU64>) {
        let spawns = Arc::new(AtomicU64::new(0));
        (WorkerPool::new(Arc::clone(&spawns)), spawns)
    }

    const TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn repeated_queries_reuse_one_worker() {
        script(&[]);
        let (mut pool, spawns) = pool();
        let now = Instant::now();
        let home = Path::new("/home/codex");
        for _ in 0..100 {
            assert_eq!(
                pool.query(home, b"q", TIMEOUT, now).unwrap(),
                b"/home/codexq"
            );
        }
        // Baseline before the persistent worker: one sandbox per query (100).
        assert_eq!(spawns.load(Ordering::Relaxed), 1);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn exited_or_invalidated_worker_is_replaced_and_the_query_retried_once() {
        let (mut pool, spawns) = pool();
        let now = Instant::now();
        let home = Path::new("/h");
        script(&[Step::Answer, Step::Exited, Step::Answer]);
        pool.query(home, b"a", TIMEOUT, now).unwrap();
        assert!(pool.query(home, b"b", TIMEOUT, now).is_ok());
        assert_eq!(spawns.load(Ordering::Relaxed), 2);
        script(&[Step::StaleFiles, Step::Answer]);
        assert!(pool.query(home, b"c", TIMEOUT, now).is_ok());
        assert_eq!(spawns.load(Ordering::Relaxed), 3);
        // Two failures in a row are reported, never looped on.
        script(&[Step::Exited, Step::Exited, Step::Answer]);
        assert!(pool.query(home, b"d", TIMEOUT, now).is_err());
        assert_eq!(spawns.load(Ordering::Relaxed), 4);
        assert_eq!(pool.len(), 0);
        script(&[]);
    }

    #[test]
    fn timeout_and_refusal_are_not_retried() {
        let (mut pool, spawns) = pool();
        let now = Instant::now();
        let home = Path::new("/h");
        script(&[Step::Timeout, Step::Answer]);
        let error = pool.query(home, b"a", TIMEOUT, now).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(pool.len(), 0, "a timed-out worker is discarded");
        script(&[Step::Refuse, Step::Answer]);
        assert!(pool.query(home, b"b", TIMEOUT, now).is_err());
        assert_eq!(pool.len(), 1, "a refusing worker stays usable");
        assert_eq!(spawns.load(Ordering::Relaxed), 2);
        script(&[]);
    }

    #[test]
    fn workers_are_kept_per_home_and_retired_when_idle_or_exited() {
        script(&[]);
        let (mut pool, spawns) = pool();
        let start = Instant::now();
        for index in 0..(MAX_WORKERS + 2) {
            let home = PathBuf::from(format!("/home/{index}"));
            pool.query(
                &home,
                b"q",
                TIMEOUT,
                start + Duration::from_secs(index as u64),
            )
            .unwrap();
        }
        assert_eq!(pool.len(), MAX_WORKERS, "least recently used are stopped");
        assert_eq!(spawns.load(Ordering::Relaxed), (MAX_WORKERS + 2) as u64);
        pool.retire(start + Duration::from_secs(10));
        assert_eq!(pool.len(), MAX_WORKERS);
        pool.retire(start + IDLE_LIMIT + Duration::from_secs(4));
        assert_eq!(pool.len(), 1, "only the most recently used remains");
        RUNNING.with(|running| *running.borrow_mut() = false);
        pool.retire(start + Duration::from_secs(10));
        RUNNING.with(|running| *running.borrow_mut() = true);
        assert_eq!(pool.len(), 0, "a worker that exited is reaped");
    }

    #[test]
    fn reader_thread_serves_queries_and_stops_on_drop() {
        // The fake script lives in the test thread; the reader's thread sees
        // an empty script and answers every query.
        let reader = CodexGoalReader::start_with::<FakeWorker>().unwrap();
        for _ in 0..3 {
            assert_eq!(
                reader.query(Path::new("/h"), b"x", TIMEOUT).unwrap(),
                b"/hx"
            );
        }
        assert_eq!(reader.spawn_count(), 1);
        drop(reader);
    }

    #[test]
    fn reader_answers_a_synthetic_goal_with_one_sandbox() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let directory = tempfile::tempdir().unwrap();
        let writer_script = r#"
import os, sqlite3, sys
d = sqlite3.connect(os.path.join(sys.argv[1], 'goals_1.sqlite'))
d.execute('pragma journal_mode=wal')
d.execute('create table _sqlx_migrations (version integer, success integer, checksum blob)')
d.execute('insert into _sqlx_migrations values (1, 1, ?)', (b'synthetic',))
d.execute('create table thread_goals (thread_id text primary key, status text, objective text)')
d.execute('insert into thread_goals values (?, ?, ?)', ('thread', 'paused', 'synthetic objective'))
d.commit()
print('ready', flush=True)
for line in sys.stdin:
    d.execute('update thread_goals set status = ?', (line.strip(),))
    d.commit()
    print('updated', flush=True)
"#;
        let mut writer = Command::new("python3")
            .args(["-u", "-c", writer_script])
            .arg(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer_output = BufReader::new(writer.stdout.take().unwrap());
        let mut line = String::new();
        writer_output.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        let reader = CodexGoalReader::start().unwrap();
        let request = br#"{"thread_id":"thread"}"#;
        let status = |reader: &CodexGoalReader| {
            let bytes = reader.query(directory.path(), request, TIMEOUT).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            value["rows"][0][1].as_str().unwrap().to_string()
        };
        for _ in 0..5 {
            assert_eq!(status(&reader), "paused");
        }
        // A committed change is visible to the same worker: no snapshot is
        // held between queries.
        {
            use std::io::Write;
            writeln!(writer.stdin.as_mut().unwrap(), "active").unwrap();
        }
        line.clear();
        writer_output.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "updated");
        assert_eq!(status(&reader), "active");
        assert_eq!(
            reader.spawn_count(),
            1,
            "baseline: one sandbox per query (6)"
        );
        drop(reader);
        drop(writer.stdin.take());
        assert!(writer.wait().unwrap().success());
    }
}
