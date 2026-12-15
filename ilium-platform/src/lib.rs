//! Operating-system primitives ilium needs on every supported platform.
//!
//! Every other crate is written against this crate's vocabulary instead of
//! against `std::os::unix`, `libc`, or procfs directly. The point is not to
//! hide the operating system -- it is to keep exactly one implementation of
//! each OS-specific decision, so adding a platform means editing the modules
//! here rather than hunting `#[cfg]` branches through the whole workspace.
//!
//! Module map:
//!
//! - [`secure_fs`] -- creating directories and files only the current user can
//!   read, which the log file, the session snapshot, and the start lock all
//!   need for the same reason, plus directory handles that never follow a link
//!   (`openat` on Unix, handle-relative `NtCreateFile` on Windows).
//! - [`file_lock`] -- one cross-process exclusive lock, used to serialize
//!   competing first-attach processes so two clients cannot start rival
//!   servers for one project.
//! - [`file_watch`] -- one shared directory-level change watcher (inotify on
//!   Linux) that tells pollers whether a file changed since they last read it.
//! - [`provider_admission`] -- two native-account finite-provider slots,
//!   acquired only in bounded IO work and retained through actual body exit.
//! - [`paths`] -- resolving a path to its real location without leaving a
//!   Windows extended-length prefix in front of it, and locating the user-wide
//!   configuration directory.
//! - [`process_control`] -- stopping a server process and asking whether one
//!   is still alive, the CLI's fallback when a graceful IPC shutdown cannot be
//!   delivered, plus replacing the current process in place when the client
//!   restarts itself.
//! - [`process_facts`] -- one process's fresh identity facts (name, argv,
//!   birth) and parent, each read with one `read(2)` from procfs.
//! - [`process_info`] -- a live process's working directory and open files,
//!   which agent detection uses to identify a running CLI's session.
//! - [`runtime_dir`] -- where sockets and debug logs live, kept short enough
//!   that a Unix-domain socket path cannot overflow `sockaddr_un`.
//! - [`detached`] -- spawning a server process that outlives its parent.
//! - [`disk_space`] -- free space on the filesystem holding a path, so a
//!   large file write can be refused up front instead of failing halfway.
//! - `interruptible_reader` (Unix only, and therefore not linked -- the module
//!   does not exist to link to when documenting any other platform) --
//!   blocking file-descriptor reads a dropped owner can wake immediately via a
//!   private pipe, so background reader threads stop without polling timers.
//! - [`thread_priority`] -- lowering one background worker thread so CPU-heavy
//!   work never competes with keystrokes and rendering.
//! - [`open_external`] -- handing a URL or path to the OS's own default
//!   browser/file-manager handler.
//! - [`owned_worker`] -- bounded worker admission, cancellation and retained
//!   join ownership; a deadline never counts as proof that a worker exited.
//!
//! Where a question genuinely cannot be answered -- [`process_info`] outside
//! Linux, macOS and Windows, where no implementation exists at all, or on any
//! of them when the target process exits between the caller's decision to
//! inspect it and the inspection itself -- the API returns "unknown" rather
//! than an error, and callers already treat that as a normal condition instead
//! of a failure.

pub mod animation_files;
pub mod animation_sandbox;
pub mod audio_backend;
pub mod child_exit_watch;
pub mod child_limits;
pub mod claude_session_record;
#[cfg(target_os = "linux")]
pub mod codex_goal_reader;
#[cfg(target_os = "linux")]
pub mod codex_goal_sandbox;
#[cfg(target_os = "linux")]
pub mod codex_goal_storage;
pub mod detached;
pub mod dir_watch;
pub mod disk_space;
pub mod file_identity;
pub mod file_lock;
pub mod file_lock_owner;
pub mod file_watch;
pub mod flatpak_host;
#[cfg(unix)]
pub mod interruptible_reader;
pub mod local_time;
pub mod minecraft;
#[cfg(windows)]
mod nofollow_windows;
pub mod open_external;
pub mod owned_worker;
pub mod paths;
#[cfg(target_os = "linux")]
mod proc_stat;
pub mod process_control;
pub mod process_facts;
pub mod process_info;
pub mod provider_admission; // Native-account finite-provider slot ownership.
pub mod pty_io;
pub mod resource_containment;
pub mod resource_fs;
pub mod runtime_dir;
pub mod secure_fs;
pub mod startup_timing;
pub mod thread_cpu;
pub mod thread_priority;
