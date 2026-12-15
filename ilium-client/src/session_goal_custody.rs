//! Conservative process-descriptor check and identity-proof reuse policy
//! shared by the provider goal readers.
//!
//! # Why a proof may be reused
//!
//! Each goal reader proves, before trusting a transcript or thread ID, that
//! the pane's agent process (pid plus pidfs inode) holds exactly that
//! transcript file open and no other one, and that the file's own metadata
//! names the expected session and project. Repeating the whole proof on every
//! 3 s tick cost ~170-200 system calls per pane. A successful proof is now
//! kept per process identity ([`ProofKey`]) and reused for at most
//! [`REPROVE_INTERVAL`]. Reuse is sound because:
//!
//! - every reuse first checks that the same process is still alive (pidfd
//!   plus pidfs inode), so PID reuse never inherits a proof;
//! - every reuse checks that the transcript path still opens the same file
//!   (device and inode), and an append-only transcript's head (session ID,
//!   project) cannot change without a new inode;
//! - provider homes come from the process's start environment, which only an
//!   `exec` could replace; the server bumps the pane's identity generation on
//!   process replacement and session invalidation, and the generation is part
//!   of the key;
//! - a session switch inside one process (a new transcript opened) is
//!   detected by the server's own session discovery (new key), by the
//!   per-provider change signals each reader checks, and at the latest by the
//!   full re-proof after [`REPROVE_INTERVAL`].
//!
//! So reuse can at worst keep showing the previous session's own verified
//! goal for one re-proof interval after an undetected in-process switch; it
//! can never show a goal belonging to another process.

use std::path::Path;
use std::time::{Duration, Instant};

/// A cached ownership proof is fully re-established at least this often.
pub(crate) const REPROVE_INTERVAL: Duration = Duration::from_secs(60);

/// Everything an ownership proof is bound to. Any difference is a new proof.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProofKey {
    pub process_id: u32,
    pub process_identity_inode: u64,
    pub identity_generation: u64,
    pub session_id: String,
    pub project: std::path::PathBuf,
    pub transcript_path: std::path::PathBuf,
}

/// How a reader must treat a cached proof on this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProofUse {
    /// No proof for this key, or it is too old: run the full proof.
    Prove,
    /// The proof may be reused after the reader's cheap live checks.
    Reuse,
}

/// The pure reuse decision: a proof is reusable only for the same key and
/// while younger than [`REPROVE_INTERVAL`].
pub(crate) fn proof_use(
    proven: Option<(&ProofKey, Instant)>,
    key: &ProofKey,
    now: Instant,
) -> ProofUse {
    match proven {
        Some((proven_key, proven_at))
            if proven_key == key && now.saturating_duration_since(proven_at) < REPROVE_INTERVAL =>
        {
            ProofUse::Reuse
        }
        _ => ProofUse::Prove,
    }
}

/// One strict descriptor pass: the process holds `file` (same device and
/// inode as opened from `expected`) and no other `.jsonl` transcript. Other
/// open JSONL files may be older or different sessions; their presence makes
/// the current session ambiguous until stronger ownership is available.
pub(crate) fn holds_only_transcript(
    process_id: u32,
    expected: &Path,
    file: &std::fs::File,
) -> bool {
    ilium_platform::process_info::transcript_descriptor_ownership(process_id, expected, file, 4096)
        .is_ok_and(|ownership| ownership.is_exclusive())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ProofKey {
        ProofKey {
            process_id: 42,
            process_identity_inode: 7,
            identity_generation: 3,
            session_id: "session-a".into(),
            project: "/project-a".into(),
            transcript_path: "/store/a.jsonl".into(),
        }
    }

    #[test]
    fn a_missing_proof_is_proved_and_a_fresh_one_reused() {
        let now = Instant::now();
        assert_eq!(proof_use(None, &key(), now), ProofUse::Prove);
        let proven = key();
        assert_eq!(
            proof_use(Some((&proven, now)), &key(), now + Duration::from_secs(3)),
            ProofUse::Reuse
        );
    }

    #[test]
    fn a_proof_is_fully_reestablished_after_the_interval() {
        let start = Instant::now();
        let proven = key();
        assert_eq!(
            proof_use(
                Some((&proven, start)),
                &key(),
                start + REPROVE_INTERVAL - Duration::from_millis(1)
            ),
            ProofUse::Reuse
        );
        assert_eq!(
            proof_use(Some((&proven, start)), &key(), start + REPROVE_INTERVAL),
            ProofUse::Prove
        );
    }

    #[test]
    fn any_identity_or_session_change_misses_the_proof() {
        let now = Instant::now();
        let proven = key();
        let variants: [fn(&mut ProofKey); 6] = [
            |key| key.process_id += 1,
            |key| key.process_identity_inode += 1,
            |key| key.identity_generation += 1,
            |key| key.session_id = "session-b".into(),
            |key| key.project = "/project-b".into(),
            |key| key.transcript_path = "/store/b.jsonl".into(),
        ];
        for change in variants {
            let mut current = key();
            change(&mut current);
            assert_eq!(
                proof_use(Some((&proven, now)), &current, now),
                ProofUse::Prove
            );
        }
    }
}
