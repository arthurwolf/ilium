//! Owned Linux sandbox process for the bounded Codex SQLite query.
//!
//! Launch is only a containment mechanism. A caller must still verify process
//! and transcript identity, bound the pipes and deadline, validate the response,
//! and check the pinned files before accepting an observation.
//!
//! Two shapes share one launcher and one fence set:
//! - [`CodexGoalSandbox`] answers one request and exits;
//! - [`PersistentCodexGoalSandbox`] stays alive and answers one request line per
//!   query, so the namespace setup and interpreter start are paid once per
//!   worker instead of once per query. Every reply is accepted only while the
//!   pinned database files are still the ones the sandbox was started with.
//!
//! The sandbox is started with `clone(CLONE_VM | CLONE_VFORK)` instead of
//! `fork`. The client is large (over a gigabyte resident), and a fork copies
//! its page tables only for the child to exec `bwrap` straight away. The vfork
//! child runs on a private stack, applies the same fences a `pre_exec` closure
//! used to (resource limits, `no_new_privs`, exactly three inherited read-only
//! descriptors, every other descriptor closed on exec) and execs.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::codex_goal_storage::PinnedCodexGoalFiles;

const QUERY_PROGRAM: &str = include_str!("codex_goal_query.py");
const BUBBLEWRAP: &str = "/usr/bin/bwrap";
const MAX_REQUEST: usize = 1024;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const PINNED_NAMES: [&str; 3] = ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"];
/// Descriptors the payload receives: stdin, stdout, stderr, then the three
/// pinned database files at 3, 4 and 5. Everything above is closed on exec.
const CHILD_DESCRIPTOR_COUNT: usize = 6;
const FIRST_PINNED_CHILD_DESCRIPTOR: usize = 3;
/// Private stack of the vfork child; it only runs a few system-call wrappers.
const CHILD_STACK_BYTES: usize = 256 * 1024;

/// Change-detection identity of the Codex goal database and its WAL
/// (device, inode, length, mtime with nanoseconds). The `-shm` file is left
/// out on purpose: readers modify it without changing the stored goals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoalDatabaseFingerprint {
    files: [(u64, u64, u64, i64, i64); 2],
}

impl GoalDatabaseFingerprint {
    /// Both files must exist; any metadata error is returned so the caller
    /// falls back to a real sandboxed read.
    pub fn capture(provider_home: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut files = [(0, 0, 0, 0, 0); 2];
        for (slot, name) in files
            .iter_mut()
            .zip(["goals_1.sqlite", "goals_1.sqlite-wal"])
        {
            let metadata = std::fs::symlink_metadata(provider_home.join(name))?;
            if !metadata.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a regular file",
                ));
            }
            *slot = (
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            );
        }
        Ok(Self { files })
    }
}

pub struct CodexGoalSandbox {
    process: ConfinedProcess,
    input: Option<File>,
    output: Option<File>,
    files: PinnedCodexGoalFiles,
}

impl CodexGoalSandbox {
    pub fn spawn(provider_home: &Path) -> io::Result<Self> {
        Self::spawn_program(provider_home, QUERY_PROGRAM, &[])
    }

    /// Start the long-lived query worker for one provider home.
    pub fn spawn_persistent(provider_home: &Path) -> io::Result<PersistentCodexGoalSandbox> {
        PersistentCodexGoalSandbox::from_sandbox(Self::spawn_program(
            provider_home,
            QUERY_PROGRAM,
            &["--serve"],
        )?)
    }

    fn spawn_program(
        provider_home: &Path,
        program: &str,
        program_arguments: &[&str],
    ) -> io::Result<Self> {
        let files = PinnedCodexGoalFiles::open(provider_home)?;
        let arguments = bubblewrap_arguments(program, program_arguments);
        let (process, input, output) =
            ConfinedProcess::spawn(BUBBLEWRAP, &arguments, files.descriptors())?;
        Ok(Self {
            process,
            input: Some(input),
            output: Some(output),
            files,
        })
    }

    pub fn take_stdin(&mut self) -> Option<File> {
        self.input.take()
    }
    pub fn take_stdout(&mut self) -> Option<File> {
        self.output.take()
    }

    /// Run one short request on an I/O worker. A timeout or error drops and
    /// reaps the sandbox, and no output is accepted after a file identity change.
    pub fn query(mut self, request: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
        if request.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "goal request too large",
            ));
        }
        let deadline = deadline_after(timeout)?;
        let mut input = self
            .take_stdin()
            .ok_or_else(|| io::Error::other("missing goal input"))?;
        input.write_all(request)?;
        drop(input);
        let mut stdout = self
            .take_stdout()
            .ok_or_else(|| io::Error::other("missing goal output"))?;
        let mut output = Vec::new();
        let mut eof = false;
        let mut exit = None;
        loop {
            if exit.is_none() {
                exit = self.try_wait()?;
            }
            if eof && exit.is_some() {
                break;
            }
            let remaining = remaining_until(deadline)?;
            let wait_ms = remaining.as_millis().clamp(1, 50) as i32;
            // After end of file only the exit is awaited: poll then just sleeps.
            let descriptor = if eof { -1 } else { stdout.as_raw_fd() };
            let Some(revents) = poll_descriptor(descriptor, wait_ms)? else {
                continue;
            };
            if revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                let mut buffer = [0; 8192];
                let count = stdout.read(&mut buffer)?;
                if count == 0 {
                    eof = true;
                    continue;
                }
                if output.len().saturating_add(count) > MAX_OUTPUT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "goal output too large",
                    ));
                }
                output.extend_from_slice(&buffer[..count]);
            }
        }
        if !exit.is_some_and(|status| status.success()) {
            return Err(io::Error::other("goal query failed"));
        }
        self.files_unchanged()?;
        Ok(output)
    }

    /// Call only on the owned I/O worker after the child has exited. A caller
    /// must apply a deadline and drop this object on timeout or cancellation.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.process.try_wait()
    }

    /// Blocking wait for a caller that owns an independently enforced deadline.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.process.wait()
    }

    pub fn files_unchanged(&mut self) -> io::Result<()> {
        if !self.process.is_reaped() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "query has not exited",
            ));
        }
        self.files.unchanged()
    }
}

/// Why a persistent query produced no answer.
#[derive(Debug)]
pub enum PersistentQueryError {
    /// The worker answered that this request has no valid result.
    Refused,
    /// The worker had already exited (it recycles itself between queries, or
    /// crashed) before it answered; a new worker may retry the request.
    WorkerExited,
    /// Transport, deadline, size or file-identity failure.
    Failed(io::Error),
}

impl PersistentQueryError {
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::Refused => io::Error::other("goal query failed"),
            Self::WorkerExited => {
                io::Error::new(io::ErrorKind::UnexpectedEof, "goal worker exited")
            }
            Self::Failed(error) => error,
        }
    }
}

/// Long-lived sandboxed query worker. Dropping it kills and reaps the sandbox.
pub struct PersistentCodexGoalSandbox {
    sandbox: CodexGoalSandbox,
    input: File,
    output: File,
    answered: u64,
}

/// What one persistent query returns: the answer, and the worker again only
/// when it is still safe to reuse. A worker whose pipe may be out of step, or
/// whose pinned files changed, is never handed back.
pub type PersistentQueryOutcome = (
    Result<Vec<u8>, PersistentQueryError>,
    Option<PersistentCodexGoalSandbox>,
);

impl PersistentCodexGoalSandbox {
    fn from_sandbox(mut sandbox: CodexGoalSandbox) -> io::Result<Self> {
        let input = sandbox
            .take_stdin()
            .ok_or_else(|| io::Error::other("missing goal input"))?;
        let output = sandbox
            .take_stdout()
            .ok_or_else(|| io::Error::other("missing goal output"))?;
        Ok(Self {
            sandbox,
            input,
            output,
            answered: 0,
        })
    }

    /// Requests answered by this worker so far.
    pub fn answered(&self) -> u64 {
        self.answered
    }

    /// Whether the worker process is still running (reaps it if it exited).
    pub fn is_running(&mut self) -> bool {
        matches!(self.sandbox.try_wait(), Ok(None))
    }

    /// Send one request line and read exactly one reply line within `timeout`.
    pub fn query(mut self, request: &[u8], timeout: Duration) -> PersistentQueryOutcome {
        if request.len() > MAX_REQUEST || request.contains(&b'\n') {
            return (
                Err(PersistentQueryError::Failed(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "goal request too large",
                ))),
                Some(self),
            );
        }
        // A replaced database, WAL or shared-memory file (for example a WAL
        // deleted and recreated while the worker was idle) is invisible to the
        // sandbox's bind mounts: start a new worker on the current files.
        if let Err(error) = self.sandbox.files.unchanged() {
            return (Err(PersistentQueryError::Failed(error)), None);
        }
        if !self.is_running() {
            return (Err(PersistentQueryError::WorkerExited), None);
        }
        match self.exchange(request, timeout) {
            Ok(line) => {
                if let Err(error) = self.sandbox.files.unchanged() {
                    return (Err(PersistentQueryError::Failed(error)), None);
                }
                self.answered = self.answered.saturating_add(1);
                if line == b"null" {
                    return (Err(PersistentQueryError::Refused), Some(self));
                }
                (Ok(line), Some(self))
            }
            Err(error) => (Err(error), None),
        }
    }

    fn exchange(
        &mut self,
        request: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, PersistentQueryError> {
        let deadline = deadline_after(timeout).map_err(PersistentQueryError::Failed)?;
        let mut framed = Vec::with_capacity(request.len() + 1);
        framed.extend_from_slice(request);
        framed.push(b'\n');
        // At most 1025 bytes into an empty pipe: this write cannot block.
        if let Err(error) = self.input.write_all(&framed) {
            return Err(if error.kind() == io::ErrorKind::BrokenPipe {
                PersistentQueryError::WorkerExited
            } else {
                PersistentQueryError::Failed(error)
            });
        }
        let mut line = Vec::new();
        loop {
            let remaining = remaining_until(deadline).map_err(PersistentQueryError::Failed)?;
            let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            let Some(revents) = poll_descriptor(self.output.as_raw_fd(), wait_ms)
                .map_err(PersistentQueryError::Failed)?
            else {
                continue;
            };
            if revents & (libc::POLLIN | libc::POLLHUP) == 0 {
                continue;
            }
            let mut buffer = [0; 8192];
            let count = self
                .output
                .read(&mut buffer)
                .map_err(PersistentQueryError::Failed)?;
            if count == 0 {
                return Err(if line.is_empty() {
                    PersistentQueryError::WorkerExited
                } else {
                    PersistentQueryError::Failed(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated goal reply",
                    ))
                });
            }
            let chunk = &buffer[..count];
            if line.len().saturating_add(count) > MAX_OUTPUT + 1 {
                return Err(PersistentQueryError::Failed(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "goal output too large",
                )));
            }
            if let Some(end) = chunk.iter().position(|byte| *byte == b'\n') {
                // The worker writes nothing it was not asked for: bytes after
                // the reply mean the pipe is out of step.
                if end + 1 != chunk.len() {
                    return Err(PersistentQueryError::Failed(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected goal output",
                    )));
                }
                line.extend_from_slice(&chunk[..end]);
                return Ok(line);
            }
            line.extend_from_slice(chunk);
        }
    }
}

fn bubblewrap_arguments(program: &str, program_arguments: &[&str]) -> Vec<String> {
    let mut arguments: Vec<String> = [
        BUBBLEWRAP,
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-uts",
        "--unshare-cgroup",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "LANG",
        "C",
        "--ro-bind",
        "/usr",
        "/usr",
        "--dir",
        "/goal",
        "--tmpfs",
        "/tmp",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
    ]
    .iter()
    .map(|argument| (*argument).to_string())
    .collect();
    for library_root in ["/lib", "/lib64"] {
        if Path::new(library_root).exists() {
            arguments.extend(["--ro-bind", library_root, library_root].map(str::to_string));
        }
    }
    for (index, name) in PINNED_NAMES.iter().enumerate() {
        arguments.push("--ro-bind-fd".to_string());
        arguments.push((FIRST_PINNED_CHILD_DESCRIPTOR + index).to_string());
        arguments.push(format!("/goal/{name}"));
    }
    arguments.extend(
        [
            "--chdir",
            "/tmp",
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            program,
        ]
        .map(str::to_string),
    );
    arguments.extend(
        program_arguments
            .iter()
            .map(|argument| (*argument).to_string()),
    );
    arguments
}

fn deadline_after(timeout: Duration) -> io::Result<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid goal deadline"))
}

fn remaining_until(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "goal query timed out"))
}

/// One `poll` on `descriptor` (or a plain sleep when it is negative). Returns
/// the ready events, `None` when nothing happened, and an error for a failed
/// pipe. Interrupted calls count as "nothing happened".
fn poll_descriptor(descriptor: RawFd, wait_ms: i32) -> io::Result<Option<libc::c_short>> {
    let mut poll_descriptor = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the caller owns the descriptor for the entire poll call.
    let ready = unsafe { libc::poll(&mut poll_descriptor, 1, wait_ms) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(None);
        }
        return Err(error);
    }
    if ready == 0 {
        return Ok(None);
    }
    if poll_descriptor.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        return Err(io::Error::other("goal output pipe failed"));
    }
    Ok(Some(poll_descriptor.revents))
}

/// A child started by [`ConfinedProcess::spawn`]. It is never reaped by
/// anything else, so its PID cannot be reused while this value lives; dropping
/// it kills and reaps the child.
struct ConfinedProcess {
    process_id: libc::pid_t,
    status: Option<ExitStatus>,
}

/// Everything the vfork child reads, prepared before `clone`: the child must
/// not allocate, lock or touch the Rust runtime.
struct ChildSetup {
    program: *const libc::c_char,
    arguments: *const *const libc::c_char,
    environment: *const *const libc::c_char,
    /// Source descriptor for each child descriptor `0..CHILD_DESCRIPTOR_COUNT`;
    /// every source is numbered above that range so no `dup2` clobbers one.
    sources: [RawFd; CHILD_DESCRIPTOR_COUNT],
    core: libc::rlimit,
    cpu: libc::rlimit,
    memory: libc::rlimit,
    unblocked: libc::sigset_t,
    /// errno of the failed setup step, written by the child before it exits.
    error: AtomicI32,
}

/// Private, owned stack for the vfork child.
struct ChildStack {
    base: *mut libc::c_void,
    length: usize,
}

impl ChildStack {
    fn new(length: usize) -> io::Result<Self> {
        // SAFETY: an anonymous private mapping with no address hint.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { base, length })
    }

    /// Stacks grow down on every supported Linux target; mmap returns a
    /// page-aligned base, so the top is suitably aligned.
    fn top(&self) -> *mut libc::c_void {
        self.base.cast::<u8>().wrapping_add(self.length).cast()
    }
}

impl Drop for ChildStack {
    fn drop(&mut self) {
        // SAFETY: the mapping is owned; CLONE_VFORK guarantees the child has
        // exec'd or exited before the parent resumes and drops it.
        unsafe {
            libc::munmap(self.base, self.length);
        }
    }
}

fn owned_descriptor(descriptor: RawFd) -> io::Result<OwnedFd> {
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful pipe2/fcntl just returned this owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn close_on_exec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut descriptors = [-1; 2];
    // SAFETY: descriptors points to two writable integers.
    if unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read = owned_descriptor(descriptors[0])?;
    let write = owned_descriptor(descriptors[1])?;
    Ok((read, write))
}

/// A close-on-exec duplicate numbered at or above `minimum`. Close-on-exec
/// keeps it out of every other child this process starts concurrently.
fn duplicate_above(descriptor: RawFd, minimum: usize) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC only creates a new descriptor.
    owned_descriptor(unsafe {
        libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, minimum as libc::c_int)
    })
}

impl ConfinedProcess {
    /// Start `program` with `arguments` (argument zero included), an empty
    /// environment, stdin and stdout pipes, stderr on `/dev/null`, and the
    /// three `pinned` descriptors as 3, 4 and 5. Returns the process and the
    /// parent's ends of the stdin and stdout pipes.
    fn spawn(
        program: &str,
        arguments: &[String],
        pinned: [RawFd; 3],
    ) -> io::Result<(Self, File, File)> {
        let invalid = |_: std::ffi::NulError| {
            io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
        };
        let program = CString::new(program).map_err(invalid)?;
        let arguments = arguments
            .iter()
            .map(|argument| CString::new(argument.as_str()).map_err(invalid))
            .collect::<io::Result<Vec<_>>>()?;
        let (stdin_read, stdin_write) = close_on_exec_pipe()?;
        let (stdout_read, stdout_write) = close_on_exec_pipe()?;
        let null: OwnedFd = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?
            .into();
        let child_side = [
            stdin_read.as_raw_fd(),
            stdout_write.as_raw_fd(),
            null.as_raw_fd(),
            pinned[0],
            pinned[1],
            pinned[2],
        ];
        let staged = child_side
            .iter()
            .map(|descriptor| duplicate_above(*descriptor, CHILD_DESCRIPTOR_COUNT))
            .collect::<io::Result<Vec<_>>>()?;
        let mut sources = [-1; CHILD_DESCRIPTOR_COUNT];
        for (slot, descriptor) in sources.iter_mut().zip(&staged) {
            *slot = descriptor.as_raw_fd();
        }
        let process_id = Self::clone_and_exec(&program, &arguments, sources)?;
        // The staged and child-side descriptors close here; the child has its own.
        drop(staged);
        Ok((
            Self {
                process_id,
                status: None,
            },
            File::from(stdin_write),
            File::from(stdout_read),
        ))
    }

    fn clone_and_exec(
        program: &CStr,
        arguments: &[CString],
        sources: [RawFd; CHILD_DESCRIPTOR_COUNT],
    ) -> io::Result<libc::pid_t> {
        let mut argument_pointers: Vec<*const libc::c_char> =
            arguments.iter().map(|argument| argument.as_ptr()).collect();
        argument_pointers.push(std::ptr::null());
        let environment: [*const libc::c_char; 1] = [std::ptr::null()];
        // SAFETY: zero is a valid initial value for sigset_t, which
        // sigemptyset/sigfillset then initialise.
        let mut unblocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut all: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: the sets are valid, writable sigset_t values.
        unsafe {
            libc::sigemptyset(&mut unblocked);
            libc::sigfillset(&mut all);
        }
        let setup = ChildSetup {
            program: program.as_ptr(),
            arguments: argument_pointers.as_ptr(),
            environment: environment.as_ptr(),
            sources,
            core: libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            },
            cpu: libc::rlimit {
                rlim_cur: 5,
                rlim_max: 5,
            },
            memory: libc::rlimit {
                rlim_cur: 512 * 1024 * 1024,
                rlim_max: 512 * 1024 * 1024,
            },
            unblocked,
            error: AtomicI32::new(0),
        };
        let stack = ChildStack::new(CHILD_STACK_BYTES)?;
        // Block every signal across the clone: a handler of this process must
        // never run in the child, which shares its memory. The child resets
        // the dispositions before it unblocks.
        // SAFETY: both sets are valid; this changes only the calling thread.
        let blocked = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut previous) };
        if blocked != 0 {
            return Err(io::Error::from_raw_os_error(blocked));
        }
        // SAFETY: the child runs `confined_child` on its own stack and reads
        // only `setup`, which lives in this frame. CLONE_VFORK suspends this
        // thread until the child has exec'd or exited, so `setup`, the
        // argument vectors and the stack all outlive the child's use of them.
        let process_id = unsafe {
            libc::clone(
                confined_child,
                stack.top(),
                libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
                std::ptr::addr_of!(setup).cast_mut().cast(),
            )
        };
        let clone_error = io::Error::last_os_error();
        // SAFETY: restores the mask saved above for the calling thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        }
        drop(stack);
        if process_id < 0 {
            return Err(clone_error);
        }
        let child_error = setup.error.load(Ordering::Acquire);
        if child_error != 0 {
            let mut failed = Self {
                process_id,
                status: None,
            };
            let _ = failed.wait();
            return Err(io::Error::from_raw_os_error(child_error));
        }
        Ok(process_id)
    }

    fn is_reaped(&self) -> bool {
        self.status.is_some()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_with(libc::WNOHANG)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_with(0)?
            .ok_or_else(|| io::Error::other("blocking wait returned no status"))
    }

    fn wait_with(&mut self, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        loop {
            let mut status = 0;
            // SAFETY: waits only for this owned, unreaped child.
            let result = unsafe { libc::waitpid(self.process_id, &mut status, flags) };
            if result == self.process_id {
                self.status = Some(ExitStatus::from_raw(status));
                return Ok(self.status);
            }
            if result == 0 {
                return Ok(None);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Drop for ConfinedProcess {
    fn drop(&mut self) {
        if self.status.is_none() {
            // SAFETY: the child is unreaped, so its PID still names it.
            unsafe {
                libc::kill(self.process_id, libc::SIGKILL);
            }
            let _ = self.wait();
        }
    }
}

/// Entry point of the vfork child. It shares the parent's memory until exec,
/// so it uses only async-signal-safe system-call wrappers and never returns
/// into Rust code of the parent.
extern "C" fn confined_child(argument: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `argument` is the parent's `ChildSetup` (see `clone_and_exec`).
    let setup = unsafe { &*argument.cast::<ChildSetup>() };
    let error = run_confined_child(setup);
    setup.error.store(error.max(1), Ordering::Release);
    // SAFETY: _exit runs no destructors, atexit or atfork handlers.
    unsafe { libc::_exit(127) }
}

/// Apply every fence and exec. Returns only on failure, with its errno.
/// Runs only in the vfork child (`confined_child`): no allocation, locking or
/// panicking code may run here, because the parent's memory and locks are
/// shared.
fn run_confined_child(setup: &ChildSetup) -> libc::c_int {
    // SAFETY: errno location of the calling thread; always valid.
    let last_error = || unsafe { *libc::__errno_location() };
    // Handlers belong to the parent and must not run in the child once
    // signals are unblocked; SIGPIPE is ignored by Rust programs and restored
    // to its default like `std::process::Command` does.
    for signal in 1..=64 {
        // SAFETY: zero is a valid sigaction value; the calls only inspect or
        // reset this process's disposition (EINVAL for reserved signals is
        // expected and ignored).
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut current) != 0 {
                continue;
            }
            let handled =
                current.sa_sigaction != libc::SIG_DFL && current.sa_sigaction != libc::SIG_IGN;
            if handled || signal == libc::SIGPIPE {
                let mut default: libc::sigaction = std::mem::zeroed();
                default.sa_sigaction = libc::SIG_DFL;
                libc::sigaction(signal, &default, std::ptr::null_mut());
            }
        }
    }
    // SAFETY: plain system calls on this child process.
    unsafe {
        if libc::setrlimit(libc::RLIMIT_CORE, &setup.core) != 0
            || libc::setrlimit(libc::RLIMIT_CPU, &setup.cpu) != 0
            || libc::setrlimit(libc::RLIMIT_AS, &setup.memory) != 0
            || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
        {
            return last_error();
        }
        // dup2 to a different number yields a descriptor without
        // close-on-exec: exactly these six cross exec.
        for (target, source) in setup.sources.iter().enumerate() {
            if libc::dup2(*source, target as libc::c_int) < 0 {
                return last_error();
            }
        }
        if libc::syscall(
            libc::SYS_close_range,
            CHILD_DESCRIPTOR_COUNT as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) != 0
        {
            return last_error();
        }
        if libc::sigprocmask(libc::SIG_SETMASK, &setup.unblocked, std::ptr::null_mut()) != 0 {
            return last_error();
        }
        libc::execve(setup.program, setup.arguments, setup.environment);
    }
    last_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::{Command, Stdio};

    fn query_fixture(program: &str) -> (tempfile::TempDir, CodexGoalSandbox) {
        let directory = tempfile::tempdir().unwrap();
        for name in ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"] {
            std::fs::write(directory.path().join(name), b"fixture").unwrap();
        }
        let sandbox = CodexGoalSandbox::spawn_program(directory.path(), program, &[]).unwrap();
        (directory, sandbox)
    }

    #[test]
    fn sandbox_query_enforces_deadline_and_returns_complete_output() {
        let (_directory, sandbox) = query_fixture("import time; time.sleep(30)");
        let started = Instant::now();
        let error = sandbox
            .query(b"{}", Duration::from_millis(250))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));

        let (_directory, sandbox) = query_fixture("import sys; print(sys.stdin.read())");
        assert_eq!(
            sandbox.query(b"synthetic", Duration::from_secs(5)).unwrap(),
            b"synthetic\n"
        );
    }

    #[test]
    fn sandbox_query_rejects_oversized_output() {
        let (_directory, sandbox) =
            query_fixture("import sys; sys.stdout.write('x' * (8 * 1024 * 1024 + 1))");
        let error = sandbox.query(b"{}", Duration::from_secs(10)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn dropping_sandbox_stops_its_payload_and_descendant() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"] {
            std::fs::write(directory.path().join(name), b"fixture").unwrap();
        }
        let program = r#"
import os, time
os.fork()
print('ready', flush=True)
time.sleep(30)
"#;
        let mut sandbox = CodexGoalSandbox::spawn_program(directory.path(), program, &[]).unwrap();
        let mut output = BufReader::new(sandbox.take_stdout().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        drop(sandbox);
        let mut descriptor = libc::pollfd {
            fd: output.get_ref().as_raw_fd(),
            events: libc::POLLHUP,
            revents: 0,
        };
        // The process tree must close the pipe; bound the test even if it does not.
        let observed = unsafe { libc::poll(&mut descriptor, 1, 5000) };
        assert_eq!(observed, 1);
        assert_ne!(descriptor.revents & libc::POLLHUP, 0);
    }

    #[test]
    fn confined_query_cannot_use_an_inherited_writable_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"] {
            std::fs::write(directory.path().join(name), b"fixture").unwrap();
        }
        let sentinel_path = directory.path().join("sentinel");
        let sentinel = std::fs::File::create(&sentinel_path).unwrap();
        // Use a high descriptor so the sandbox payload cannot confuse a reused
        // standard stream or startup descriptor with the inherited handle.
        let raw = unsafe { libc::fcntl(sentinel.as_raw_fd(), libc::F_DUPFD, 1000) };
        assert!(raw >= 1000);
        let inherited = unsafe { OwnedFd::from_raw_fd(raw) };
        let program = format!(
            r#"
import errno, os
try:
    os.write({raw}, b'changed')
except OSError as error:
    assert error.errno == errno.EBADF
else:
    raise AssertionError('writable descriptor survived exec')
print('blocked')
"#
        );
        let mut sandbox = CodexGoalSandbox::spawn_program(directory.path(), &program, &[]).unwrap();
        drop(inherited);
        let mut output = String::new();
        sandbox
            .take_stdout()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(sandbox.wait().unwrap().success());
        sandbox.files_unchanged().unwrap();
        assert_eq!(output.trim(), "blocked");
        assert_eq!(std::fs::read(sentinel_path).unwrap(), b"");
    }

    #[test]
    fn confined_goal_query_reads_wal_without_changing_provider_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = start_synthetic_goal_writer(directory.path());
        let names = ["goals_1.sqlite", "goals_1.sqlite-wal", "goals_1.sqlite-shm"];
        let before: Vec<_> = names
            .iter()
            .map(|name| std::fs::read(directory.path().join(name)).unwrap())
            .collect();
        let times: Vec<_> = names
            .iter()
            .map(|name| {
                let metadata = std::fs::metadata(directory.path().join(name)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        let mut sandbox = CodexGoalSandbox::spawn(directory.path()).unwrap();
        assert_eq!(
            sandbox.files_unchanged().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        sandbox
            .take_stdin()
            .unwrap()
            .write_all(br#"{"thread_id":"thread"}"#)
            .unwrap();
        let mut output = Vec::new();
        sandbox
            .take_stdout()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        assert!(sandbox.wait().unwrap().success());
        sandbox.files_unchanged().unwrap();
        let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            result["rows"],
            serde_json::json!([["thread", "paused", "synthetic objective"]])
        );
        let after_times: Vec<_> = names
            .iter()
            .map(|name| {
                let metadata = std::fs::metadata(directory.path().join(name)).unwrap();
                (metadata.accessed().ok(), metadata.modified().ok())
            })
            .collect();
        let after: Vec<_> = names
            .iter()
            .map(|name| std::fs::read(directory.path().join(name)).unwrap())
            .collect();
        assert_eq!(before, after);
        assert_eq!(times, after_times);
        drop(writer.stdin.take());
        assert!(writer.wait().unwrap().success());
    }

    /// Start a synthetic Codex goal database in WAL mode under `directory`;
    /// the writer keeps its connection open until its stdin closes.
    fn start_synthetic_goal_writer(directory: &Path) -> std::process::Child {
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
sys.stdin.read()
"#;
        let mut writer = Command::new("python3")
            .args(["-u", "-c", writer_script])
            .arg(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(writer.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        writer
    }

    fn fixture_directory() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for name in PINNED_NAMES {
            std::fs::write(directory.path().join(name), b"fixture").unwrap();
        }
        directory
    }

    fn persistent_fixture(program: &str) -> (tempfile::TempDir, PersistentCodexGoalSandbox) {
        let directory = fixture_directory();
        let sandbox = CodexGoalSandbox::spawn_program(directory.path(), program, &[]).unwrap();
        let worker = PersistentCodexGoalSandbox::from_sandbox(sandbox).unwrap();
        (directory, worker)
    }

    fn hangs_up_within(descriptor: &OwnedFd, timeout_ms: i32) -> bool {
        let mut poll_descriptor = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLHUP,
            revents: 0,
        };
        // SAFETY: the descriptor is owned for the whole call.
        let observed = unsafe { libc::poll(&mut poll_descriptor, 1, timeout_ms) };
        observed == 1 && poll_descriptor.revents & libc::POLLHUP != 0
    }

    #[test]
    fn vfork_launch_keeps_resource_limits_and_no_new_privs() {
        let program = r#"
import resource
limits = [resource.getrlimit(kind) for kind in (resource.RLIMIT_CORE, resource.RLIMIT_CPU, resource.RLIMIT_AS)]
flag = [line.split()[1] for line in open('/proc/self/status') if line.startswith('NoNewPrivs:')]
print(limits, flag)
"#;
        let directory = fixture_directory();
        let mut sandbox = CodexGoalSandbox::spawn_program(directory.path(), program, &[]).unwrap();
        let mut output = String::new();
        sandbox
            .take_stdout()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(sandbox.wait().unwrap().success());
        assert_eq!(
            output.trim(),
            "[(0, 0), (5, 5), (536870912, 536870912)] ['1']"
        );
    }

    #[test]
    fn vfork_launch_reports_a_failed_exec_and_reaps_the_child() {
        let directory = fixture_directory();
        let files = PinnedCodexGoalFiles::open(directory.path()).unwrap();
        let Err(error) = ConfinedProcess::spawn(
            "/nonexistent/ilium-goal-launcher",
            &["/nonexistent/ilium-goal-launcher".to_string()],
            files.descriptors(),
        ) else {
            panic!("exec of a missing program must fail");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let error =
            ConfinedProcess::spawn("/bin/true", &["nul\0byte".to_string()], files.descriptors());
        assert!(
            error.is_err(),
            "an argument with NUL is rejected before launch"
        );
    }

    #[test]
    fn persistent_worker_answers_many_queries_with_one_process() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = start_synthetic_goal_writer(directory.path());
        let mut worker = CodexGoalSandbox::spawn_persistent(directory.path()).unwrap();
        let process_id = worker.sandbox.process.process_id;
        for _ in 0..5 {
            let (result, returned) =
                worker.query(br#"{"thread_id":"thread"}"#, Duration::from_secs(10));
            let result: serde_json::Value = serde_json::from_slice(&result.unwrap()).unwrap();
            assert_eq!(
                result["rows"],
                serde_json::json!([["thread", "paused", "synthetic objective"]])
            );
            worker = returned.expect("a healthy worker is handed back");
            assert_eq!(worker.sandbox.process.process_id, process_id);
        }
        let (result, returned) =
            worker.query(br#"{"thread_id":"missing"}"#, Duration::from_secs(10));
        let result: serde_json::Value = serde_json::from_slice(&result.unwrap()).unwrap();
        assert_eq!(result["rows"], serde_json::json!([]));
        let worker = returned.unwrap();
        // An invalid request is refused, and the worker stays usable.
        let (result, returned) = worker.query(b"not json", Duration::from_secs(10));
        assert!(matches!(result, Err(PersistentQueryError::Refused)));
        let mut worker = returned.unwrap();
        assert_eq!(worker.answered(), 7);
        assert!(worker.is_running());
        assert_eq!(worker.sandbox.process.process_id, process_id);
        drop(worker);
        drop(writer.stdin.take());
        assert!(writer.wait().unwrap().success());
    }

    #[test]
    fn persistent_worker_is_discarded_after_a_provider_directory_change() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = start_synthetic_goal_writer(directory.path());
        let worker = CodexGoalSandbox::spawn_persistent(directory.path()).unwrap();
        let request = br#"{"thread_id":"thread"}"#;
        let (result, returned) = worker.query(request, Duration::from_secs(10));
        assert!(result.is_ok());
        let worker = returned.unwrap();
        // Any entry change may be a replaced database file the sandbox cannot see.
        std::fs::write(directory.path().join("unrelated-entry"), b"x").unwrap();
        let (result, returned) = worker.query(request, Duration::from_secs(10));
        assert!(matches!(result, Err(PersistentQueryError::Failed(_))));
        assert!(returned.is_none(), "a worker on stale pins is never reused");
        let fresh = CodexGoalSandbox::spawn_persistent(directory.path()).unwrap();
        let (result, _) = fresh.query(request, Duration::from_secs(10));
        assert!(result.is_ok(), "a new worker pins the current files");
        drop(writer.stdin.take());
        assert!(writer.wait().unwrap().success());
    }

    #[test]
    fn persistent_worker_timeout_discards_the_worker() {
        let (_directory, worker) = persistent_fixture("import time; time.sleep(30)");
        let started = Instant::now();
        let (result, returned) = worker.query(b"{}", Duration::from_millis(250));
        match result {
            Err(PersistentQueryError::Failed(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut)
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(returned.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn persistent_worker_exit_is_reported_as_retryable() {
        let (_directory, worker) = persistent_fixture("pass");
        let (result, returned) = worker.query(b"{}", Duration::from_secs(5));
        assert!(matches!(result, Err(PersistentQueryError::WorkerExited)));
        assert!(returned.is_none());
    }

    #[test]
    fn persistent_worker_output_out_of_step_discards_the_worker() {
        let (_directory, worker) = persistent_fixture(
            "import sys, time; sys.stdin.readline(); sys.stdout.write('a\\nb\\n'); sys.stdout.flush(); time.sleep(5)",
        );
        let (result, returned) = worker.query(b"{}", Duration::from_secs(5));
        assert!(matches!(result, Err(PersistentQueryError::Failed(_))));
        assert!(returned.is_none());
    }

    #[test]
    fn dropping_persistent_worker_stops_its_sandbox() {
        let (_directory, worker) = persistent_fixture("import sys; sys.stdin.read()");
        // SAFETY: duplicating an owned descriptor creates a new owned one.
        let output = unsafe {
            OwnedFd::from_raw_fd(libc::fcntl(
                worker.output.as_raw_fd(),
                libc::F_DUPFD_CLOEXEC,
                0,
            ))
        };
        drop(worker);
        assert!(hangs_up_within(&output, 5000));
    }
}
