//! Cheap, fresh facts about one process, read straight from the OS.
//!
//! The server re-checks process identity many times a second (before agent-
//! directed input, before a session-discovery result is trusted) and keeps a
//! host-wide parent map for agent detection. A sysinfo `System` answers both,
//! but a fresh one re-reads `/proc/stat` (boot time) and `/proc/uptime` and
//! several per-process files on every call. These functions read only the
//! files the question needs, each with one `read(2)` (see `proc_stat`).
//!
//! Linux only; elsewhere every answer is "unsupported"/"unknown" and callers
//! keep their portable sysinfo path.

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// What [`observe_process_identity`] saw for one PID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessIdentityObservation {
    /// Every fact below belongs to one process instance.
    Observed(ProcessIdentityFacts),
    /// No process has this PID (or it vanished while being read).
    Absent,
    /// This platform has no cheap reader, or the read failed for another
    /// reason; callers fall back to their portable path.
    Unsupported,
}

/// The facts agent identity matching uses, from one process instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessIdentityFacts {
    /// Kernel command name (`comm`), lossily decoded, as sysinfo names it.
    pub kernel_name: String,
    /// Current argv, split exactly as sysinfo splits it on Linux.
    pub arguments: Vec<std::ffi::OsString>,
    /// Whole seconds between boot and process birth, computed as sysinfo
    /// computes it (`start ticks / clock ticks per second`, truncated). Add
    /// the boot time to get sysinfo's `start_time()`.
    pub started_after_boot_seconds: u64,
    /// Zombie or dead.
    pub has_exited: bool,
}

/// Reads `comm`, state, birth and argv of `process_id`, all from one process
/// instance.
///
/// The `/proc/<pid>` directory is opened first and both files are opened
/// relative to it. A procfs directory handle is bound to the process it was
/// opened for: once that process is gone, opening a file through it fails
/// even if the PID has been reused, so the `stat` and `cmdline` read here can
/// never come from two different processes.
#[cfg(target_os = "linux")]
pub fn observe_process_identity(process_id: u32) -> ProcessIdentityObservation {
    let directory = match open_process_directory(process_id) {
        Ok(directory) => directory,
        Err(error) => return absent_or_unsupported(error),
    };
    let stat = match open_relative(&directory, c"stat")
        .and_then(crate::proc_stat::read_stat_with_name_from)
    {
        Ok(stat) => stat,
        Err(error) => return absent_or_unsupported(error),
    };
    let arguments = match open_relative(&directory, c"cmdline")
        .and_then(crate::proc_stat::read_command_line_from)
    {
        Ok(arguments) => arguments,
        Err(error) => return absent_or_unsupported(error),
    };
    let (stat, kernel_name) = stat;
    let Some(ticks_per_second) = clock_ticks_per_second() else {
        return ProcessIdentityObservation::Unsupported;
    };
    ProcessIdentityObservation::Observed(ProcessIdentityFacts {
        kernel_name,
        arguments,
        started_after_boot_seconds: stat.start_ticks / ticks_per_second,
        has_exited: stat.has_exited(),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn observe_process_identity(_process_id: u32) -> ProcessIdentityObservation {
    ProcessIdentityObservation::Unsupported
}

/// The parent of one process, from a single `stat` read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessParentRead {
    /// The parent PID at the moment of the read (0 for the kernel's roots).
    Parent(u32),
    /// The process no longer exists.
    Gone,
    /// The read failed for another reason (permission, unsupported platform);
    /// the caller must not assume anything about the parent.
    Unknown,
}

/// Reads only the parent PID of `process_id` (one open, one read, one close).
#[cfg(target_os = "linux")]
pub fn read_process_parent(process_id: u32) -> ProcessParentRead {
    match crate::proc_stat::read_stat(process_id) {
        Ok(stat) => ProcessParentRead::Parent(stat.parent_id),
        Err(error) if is_gone(&error) => ProcessParentRead::Gone,
        Err(_) => ProcessParentRead::Unknown,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn read_process_parent(_process_id: u32) -> ProcessParentRead {
    ProcessParentRead::Unknown
}

#[cfg(target_os = "linux")]
fn open_process_directory(process_id: u32) -> std::io::Result<OwnedFd> {
    let path = std::ffi::CString::new(format!("/proc/{process_id}"))
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `path` is a valid NUL-terminated string for the whole call.
    let descriptor = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `open` returned a new descriptor this function now owns.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

#[cfg(target_os = "linux")]
fn open_relative(directory: &OwnedFd, name: &std::ffi::CStr) -> std::io::Result<std::fs::File> {
    // SAFETY: `directory` is a live descriptor and `name` is NUL-terminated.
    let descriptor = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor this function now owns.
    Ok(unsafe { std::fs::File::from_raw_fd(descriptor) })
}

/// `ENOENT` (no such PID, or the directory handle's process is gone) and
/// `ESRCH` (the process exited during the read) both mean "gone".
#[cfg(target_os = "linux")]
fn is_gone(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn absent_or_unsupported(error: std::io::Error) -> ProcessIdentityObservation {
    if is_gone(&error) {
        ProcessIdentityObservation::Absent
    } else {
        ProcessIdentityObservation::Unsupported
    }
}

/// `sysconf(_SC_CLK_TCK)`, the unit of `stat`'s start time; sysinfo divides
/// by the same value.
#[cfg(target_os = "linux")]
fn clock_ticks_per_second() -> Option<u64> {
    static TICKS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *TICKS.get_or_init(|| {
        // SAFETY: `sysconf` has no memory-safety preconditions.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        u64::try_from(ticks).ok().filter(|ticks| *ticks > 0)
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn observes_this_process_and_reports_missing_ones_as_absent() {
        let ProcessIdentityObservation::Observed(own) =
            observe_process_identity(std::process::id())
        else {
            panic!("own process must be observable");
        };
        assert!(!own.has_exited);
        assert!(!own.kernel_name.is_empty());
        assert!(!own.arguments.is_empty());
        // PID 0 never has a procfs directory.
        assert_eq!(
            observe_process_identity(0),
            ProcessIdentityObservation::Absent
        );
    }

    #[test]
    fn reads_the_parent_of_a_child_and_reports_a_reaped_child_as_gone() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        assert_eq!(
            read_process_parent(child.id()),
            ProcessParentRead::Parent(std::process::id())
        );
        child.kill().expect("kill sleep");
        child.wait().expect("reap sleep");
        assert_eq!(read_process_parent(child.id()), ProcessParentRead::Gone);
    }

    #[test]
    fn an_exited_unreaped_child_is_observed_as_exited() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let process_id = child.id();
        // Wait for the zombie without reaping it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match observe_process_identity(process_id) {
                ProcessIdentityObservation::Observed(facts) if facts.has_exited => break,
                _ if std::time::Instant::now() >= deadline => panic!("child never exited"),
                _ => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        child.wait().expect("reap true");
    }
}
