//! Containment of hardware workloads in one kernel-enforced unit (a systemd
//! user scope on cgroup v2), plus the process facts the resource authority
//! checks. Process groups are not enough: a descendant can leave its group but
//! stays in its cgroup unless it deliberately asks to be moved.
//!
//! Limit: processes of the same user can move themselves to another unit (for
//! example by calling `systemd-run`). Containment catches daemonized and
//! orphaned descendants; it is not a security boundary against hostile code.
use std::io;

/// What the kernel currently says about one observed unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    Populated,
    Empty,
    Removed,
}

#[cfg(target_os = "linux")]
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Refuses on hosts where a workload unit cannot be created and observed.
pub fn containment_available() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if !std::path::Path::new(CGROUP_ROOT)
            .join("cgroup.controllers")
            .exists()
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cgroup v2 is not mounted",
            ));
        }
        let probe = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
            .stdin(std::process::Stdio::null())
            .output()?;
        if !probe.status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the systemd user manager cannot create scopes: {}",
                    String::from_utf8_lossy(&probe.stderr).trim()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "workload containment requires Linux cgroup v2",
        ))
    }
}

/// The command that runs `program` inside a new unit named `unit`. Scope mode
/// executes in place, so standard streams, environment and exit status carry.
pub fn contained_command(unit: &str, program: &std::ffi::OsStr) -> std::process::Command {
    let mut command = std::process::Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--unit={unit}"))
        .arg("--")
        .arg(program);
    command
}

/// The cgroup path of `process_id`, only if it is the scope named `unit`.
pub fn process_unit_path(process_id: u32, unit: &str) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{process_id}/cgroup"))?;
        text.lines()
            .find_map(|line| line.strip_prefix("0::"))
            .filter(|path| path.rsplit('/').next() == Some(&format!("{unit}.scope")))
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("process is not inside the expected workload unit"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (process_id, unit);
        containment_available().map(|()| String::new())
    }
}

/// Reads a previously observed unit, descendants included. Any doubt is an
/// error, never evidence of an end.
pub fn unit_state(cgroup_path: &str) -> io::Result<UnitState> {
    #[cfg(target_os = "linux")]
    {
        if !cgroup_path.starts_with('/') || cgroup_path.split('/').any(|part| part == "..") {
            return Err(io::Error::other("invalid cgroup path"));
        }
        let root = std::path::Path::new(CGROUP_ROOT);
        std::fs::metadata(root.join("cgroup.controllers"))?;
        let directory = root.join(&cgroup_path[1..]);
        match std::fs::read_to_string(directory.join("cgroup.events")) {
            Ok(events) => match events
                .lines()
                .find_map(|line| line.strip_prefix("populated "))
            {
                Some("0") => Ok(UnitState::Empty),
                Some("1") => Ok(UnitState::Populated),
                _ => Err(io::Error::other("unreadable cgroup population")),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(UnitState::Removed),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cgroup_path;
        containment_available().map(|()| UnitState::Populated)
    }
}

/// Processes currently inside a unit, descendants' sub-units included.
pub fn unit_processes(cgroup_path: &str) -> io::Result<Vec<(u32, String)>> {
    #[cfg(target_os = "linux")]
    {
        if !cgroup_path.starts_with('/') || cgroup_path.split('/').any(|part| part == "..") {
            return Err(io::Error::other("invalid cgroup path"));
        }
        let mut pending = vec![std::path::Path::new(CGROUP_ROOT).join(&cgroup_path[1..])];
        let mut found = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory)?.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    pending.push(entry.path());
                }
            }
            let Ok(listed) = std::fs::read_to_string(directory.join("cgroup.procs")) else {
                continue;
            };
            for process_id in listed.lines().filter_map(|line| line.parse::<u32>().ok()) {
                let command = std::fs::read(format!("/proc/{process_id}/cmdline"))
                    .map(|bytes| {
                        String::from_utf8_lossy(&bytes)
                            .replace(|c: char| c.is_control(), " ")
                            .trim()
                            .to_owned()
                    })
                    .unwrap_or_default();
                found.push((process_id, command));
            }
        }
        Ok(found)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cgroup_path;
        containment_available().map(|()| Vec::new())
    }
}

/// First live process, other than `excluded`, whose command line names any of
/// `needles`. A hit proves a legacy workload is alive; no hit proves nothing.
pub fn process_naming(needles: &[&str], excluded: &[u32]) -> io::Result<Option<u32>> {
    #[cfg(target_os = "linux")]
    {
        for entry in std::fs::read_dir("/proc")? {
            let Some(process_id) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if excluded.contains(&process_id) {
                continue;
            }
            // Processes may vanish or belong to another user while scanning.
            let Ok(bytes) = std::fs::read(format!("/proc/{process_id}/cmdline")) else {
                continue;
            };
            let named = bytes
                .split(|byte| *byte == 0)
                .any(|argument| needles.iter().any(|needle| argument == needle.as_bytes()));
            if named {
                return Ok(Some(process_id));
            }
        }
        Ok(None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (needles, excluded);
        Ok(None)
    }
}

/// Whether `process_id` or any ancestor is one of `agents`, is named like a
/// coding agent, or carries an agent CLI's environment marker. Errors mean the
/// caller cannot be vouched for.
pub fn descends_from_agent(process_id: u32, agents: &[u32]) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        const MARKERS: [&[u8]; 3] = [b"CLAUDECODE=", b"CODEX_THREAD_ID=", b"CODEX_SANDBOX="];
        let environment = std::fs::read(format!("/proc/{process_id}/environ"))?;
        if environment
            .split(|byte| *byte == 0)
            .any(|entry| MARKERS.iter().any(|marker| entry.starts_with(marker)))
        {
            return Ok(true);
        }
        let mut current = process_id;
        for _ in 0..128 {
            if current <= 1 {
                return Ok(false);
            }
            if agents.contains(&current) {
                return Ok(true);
            }
            let stat = std::fs::read_to_string(format!("/proc/{current}/stat"))?;
            let (head, tail) = stat
                .rsplit_once(") ")
                .ok_or_else(|| io::Error::other("malformed process stat"))?;
            let name = head.split_once('(').map_or("", |(_, name)| name);
            if matches!(name, "claude" | "codex") {
                return Ok(true);
            }
            current = tail
                .split_whitespace()
                .nth(1)
                .and_then(|parent| parent.parse().ok())
                .ok_or_else(|| io::Error::other("missing parent process"))?;
        }
        Err(io::Error::other("process ancestry too deep"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (process_id, agents);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "caller ancestry cannot be inspected",
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn absent_unit_is_removed_and_traversal_is_refused() {
        assert_eq!(
            unit_state("/ilium-resource-absent.scope").unwrap(),
            UnitState::Removed
        );
        assert!(unit_state("/../etc").is_err());
    }
    #[test]
    fn legacy_scan_needs_a_whole_argument() {
        let marker = "ilium-legacy-marker-83621";
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 30; true", marker])
            .spawn()
            .unwrap();
        // `spawn` returns only after exec, so the command line is visible.
        assert_eq!(process_naming(&[marker], &[]).unwrap(), Some(child.id()));
        assert_eq!(process_naming(&[marker], &[child.id()]).unwrap(), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }
    #[test]
    fn listed_ancestor_counts_as_agent() {
        let own = std::process::id();
        assert!(descends_from_agent(own, &[own]).unwrap());
    }
}
