//! Fresh process evidence for agent-directed delivery. Cached detection alone
//! cannot authorize a write after an exit, PID reuse or in-place exec.

use ilium_detect::AgentIdentity;
use ilium_platform::process_facts::{self, ProcessIdentityObservation};
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

/// Whether `identity` still names the live process detection matched.
///
/// This is a preflight observation, not an atomic promise that the process
/// cannot exit between inspection and the subsequent PTY admission.
///
/// The proof needs three fresh facts of the process now holding the PID: it
/// is alive, it has the recorded birth (so it is not a recycled PID), and its
/// current name or argv still names the recorded agent (so it has not
/// exec'ed into something else). A pidfd cannot replace this: the PID here is
/// the agent's, not the pane root whose pidfd the server holds, and no pidfd
/// observes an in-place `exec`. Detection's cached process table cannot
/// either: sysinfo fixes a Linux process's name at first read and keeps its
/// first argv.
///
/// So the facts are read straight from procfs, `stat` and `cmdline` through
/// one `/proc/<pid>` directory handle (which pins one process instance, see
/// `process_facts::observe_process_identity`), instead of building a fresh
/// sysinfo `System` per check. The fresh `System` re-read `/proc/stat` for the
/// boot time and `/proc/uptime` every time; birth seconds are computed here
/// exactly as sysinfo computes `start_time()` (`ticks / CLK_TCK + boot time`)
/// with the boot time read once per server process through the same sysinfo
/// function, next to the detection table's own reading (see
/// [`cached_boot_time_unix_seconds`]). The identities detection records were
/// computed with that table's frozen boot time, so the cached value matches
/// them at least as well as a fresh read did.
///
/// To keep every negative answer exactly as before, a birth mismatch (the
/// usual sign of PID reuse, rare) and any platform without the cheap reader
/// re-check through the fresh sysinfo `System`.
pub(crate) fn matches_current_agent_identity(identity: &AgentIdentity) -> bool {
    if identity.pid == 0 || identity.started_at_unix_seconds == 0 {
        return false;
    }
    match process_facts::observe_process_identity(identity.pid) {
        ProcessIdentityObservation::Observed(facts) => {
            let started_at_unix_seconds = facts
                .started_after_boot_seconds
                .saturating_add(cached_boot_time_unix_seconds());
            if started_at_unix_seconds != identity.started_at_unix_seconds {
                return matches_through_fresh_system(identity);
            }
            observed_identity_matches(
                identity,
                identity.pid,
                started_at_unix_seconds,
                !facts.has_exited,
                &ilium_detect::identifying_names(&facts.kernel_name, &facts.arguments),
            )
        }
        ProcessIdentityObservation::Absent => false,
        ProcessIdentityObservation::Unsupported => matches_through_fresh_system(identity),
    }
}

/// sysinfo's boot time, read once. See [`matches_current_agent_identity`].
///
/// `/proc/stat`'s boot time can read one second apart across reads (see
/// `pane::is_same_agent_process`), and a sysinfo `System` freezes the value it
/// read at creation. The detection loop primes this cache right after creating
/// its long-lived table, so both use the same reading and the start times
/// recorded in identities compare equal here; a fresh `System` per check could
/// disagree with them by that one second.
pub(crate) fn cached_boot_time_unix_seconds() -> u64 {
    static BOOT_TIME: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BOOT_TIME.get_or_init(System::boot_time)
}

/// The portable proof: refresh only this process, including its current
/// arguments. A fresh System avoids retaining stale names across exec on
/// platforms that cache them.
fn matches_through_fresh_system(identity: &AgentIdentity) -> bool {
    let process_id = Pid::from_u32(identity.pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[process_id]),
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cmd(UpdateKind::Always),
    );
    let Some(process) = system.process(process_id) else {
        return false;
    };
    observed_identity_matches(
        identity,
        process.pid().as_u32(),
        process.start_time(),
        process.exists()
            && !matches!(
                process.status(),
                ProcessStatus::Zombie | ProcessStatus::Dead
            ),
        &ilium_detect::identifying_process_names(process),
    )
}

fn observed_identity_matches(
    identity: &AgentIdentity,
    process_id: u32,
    started_at_unix_seconds: u64,
    exists: bool,
    names: &[String],
) -> bool {
    exists
        && process_id == identity.pid
        && identity.started_at_unix_seconds != 0
        && started_at_unix_seconds == identity.started_at_unix_seconds
        && !identity.process_name.is_empty()
        && names.iter().any(|name| name == &identity.process_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> AgentIdentity {
        AgentIdentity {
            class: ilium_core::AgentClass::Codex,
            pid: 123,
            started_at_unix_seconds: 456,
            process_name: "codex".into(),
            matched_signature: "codex".into(),
            process_tree_depth: 1,
        }
    }

    #[test]
    fn cached_identity_cannot_authorize_exit_reuse_or_exec() {
        let identity = identity();
        let names = vec!["codex".into()];
        assert!(observed_identity_matches(&identity, 123, 456, true, &names));
        assert!(!observed_identity_matches(
            &identity, 123, 456, false, &names
        ));
        assert!(!observed_identity_matches(
            &identity, 124, 456, true, &names
        ));
        assert!(!observed_identity_matches(
            &identity, 123, 457, true, &names
        ));
        assert!(!observed_identity_matches(
            &identity,
            123,
            456,
            true,
            &["sh".into()],
        ));
        let mut unknown = identity;
        unknown.started_at_unix_seconds = 0;
        assert!(!observed_identity_matches(&unknown, 123, 0, true, &names));
        assert!(!matches_current_agent_identity(&unknown));
    }

    #[test]
    fn a_fresh_real_process_matches_only_its_observed_birth_and_name() {
        let process_id = sysinfo::get_current_pid().unwrap();
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[process_id]),
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );
        let process = system.process(process_id).unwrap();
        let mut identity = identity();
        identity.pid = process_id.as_u32();
        identity.started_at_unix_seconds = process.start_time();
        identity.process_name = ilium_detect::identifying_process_names(process)[0].clone();
        assert!(matches_current_agent_identity(&identity));
        identity.started_at_unix_seconds += 1;
        assert!(!matches_current_agent_identity(&identity));
        identity.started_at_unix_seconds -= 1;
        identity.process_name = "a-different-executable".into();
        assert!(!matches_current_agent_identity(&identity));
    }

    /// The procfs reader must produce exactly what a fresh sysinfo `System`
    /// reports, or the cheap path would change answers.
    #[cfg(target_os = "linux")]
    #[test]
    fn procfs_facts_agree_with_a_fresh_sysinfo_system() {
        let process_id = sysinfo::get_current_pid().unwrap();
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[process_id]),
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );
        let process = system.process(process_id).unwrap();
        let ProcessIdentityObservation::Observed(facts) =
            process_facts::observe_process_identity(process_id.as_u32())
        else {
            panic!("own process must be observable");
        };
        assert_eq!(
            facts.started_after_boot_seconds + cached_boot_time_unix_seconds(),
            process.start_time()
        );
        assert_eq!(
            ilium_detect::identifying_names(&facts.kernel_name, &facts.arguments),
            ilium_detect::identifying_process_names(process)
        );
        assert!(!facts.has_exited);
    }
}
