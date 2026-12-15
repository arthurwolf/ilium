//! Private, bounded restart cache for incremental session statistics.
//! Cache entries are advisory: an invalid or unavailable entry is a miss.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::StatsRequest;
use crate::session_stats::StatsAccumulator;

const VERSION: u32 = 4;
// JSON containers can expand in memory, so the read bound is much smaller
// than the separately admitted decoder workspace.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const ANCHOR_BYTES: u64 = 4096;
const SLOTS: u8 = 64;

pub(super) fn source_identity(
    path: &Path,
) -> io::Result<ilium_platform::file_identity::FileIdentity> {
    ilium_platform::file_identity::identity(&ilium_platform::secure_fs::open_regular_file(path)?)
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
struct Owner {
    transcript_hint: Option<PathBuf>,
    class: ilium_core::AgentClass,
    session_id: String,
    project_path: PathBuf,
    home: PathBuf,
}
impl From<&StatsRequest> for Owner {
    fn from(request: &StatsRequest) -> Self {
        Self {
            transcript_hint: request.transcript_hint.clone(),
            class: request.class.clone(),
            session_id: request.session_id.clone(),
            project_path: request.project_path.clone(),
            home: request.home.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Fingerprint {
    path: PathBuf,
    offset: u64,
    device: u64,
    inode: u64,
    digest: Vec<u8>,
}
impl Fingerprint {
    fn capture(path: &Path, offset: u64) -> io::Result<Self> {
        let mut file = ilium_platform::secure_fs::open_regular_file(path)?;
        if file.metadata()?.len() < offset {
            return Err(io::Error::other("transcript was truncated"));
        }
        let identity = ilium_platform::file_identity::identity(&file)?;
        let size = offset.min(ANCHOR_BYTES) as usize;
        let mut bytes = vec![0; size];
        file.read_exact(&mut bytes)?;
        let mut hash = Sha256::new();
        hash.update(&bytes);
        file.seek(SeekFrom::Start(offset.saturating_sub(size as u64)))?;
        file.read_exact(&mut bytes)?;
        hash.update(&bytes);
        Ok(Self {
            path: path.to_path_buf(),
            offset,
            device: identity.device,
            inode: identity.inode,
            digest: hash.finalize().to_vec(),
        })
    }
    fn valid(&self) -> bool {
        Self::capture(&self.path, self.offset).is_ok_and(|other| {
            self.device == other.device && self.inode == other.inode && self.digest == other.digest
        })
    }
}

/// Same transcript file, same offset and same bytes before that offset.
fn same_position(saved: &Fingerprint, current: &Fingerprint) -> bool {
    saved.path == current.path
        && saved.offset == current.offset
        && saved.device == current.device
        && saved.inode == current.inode
        && saved.digest == current.digest
}

#[derive(Serialize, Deserialize)]
struct Cache {
    version: u32,
    owner: Owner,
    main: Fingerprint,
    extra: Vec<Fingerprint>,
    accumulator: StatsAccumulator,
}

fn slot(request: &StatsRequest) -> Option<PathBuf> {
    #[cfg(test)]
    let root = request.home.join(".cache/ilium");
    #[cfg(not(test))]
    let root = directories::ProjectDirs::from("", "", "ilium")?
        .cache_dir()
        .to_path_buf();
    let key = serde_json::to_vec(&Owner::from(request)).ok()?;
    let hash = Sha256::digest(key);
    Some(
        root.join("session-statistics")
            .join(format!("slot-{:02}.json", hash[0] % SLOTS)),
    )
}

fn read(path: &Path, request: &StatsRequest) -> Option<Cache> {
    let file = ilium_platform::secure_fs::open_regular_file(path).ok()?;
    ilium_platform::secure_fs::validate_private_open_file(&file).ok()?;
    let length = file.metadata().ok()?.len();
    if length > MAX_BYTES {
        return None;
    }
    // One sized read: a slot is hundreds of kilobytes, and `BufReader` would
    // fetch it in 8 KiB pieces.
    let mut bytes = Vec::with_capacity(length as usize + 1);
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let cache: Cache = serde_json::from_slice(&bytes).ok()?;
    cache.accumulator.check_bounds().ok()?;
    if cache.version != VERSION
        || cache.owner != Owner::from(request)
        || cache.accumulator.class() != &request.class
        || cache.accumulator.offset() != cache.main.offset
        || !cache.main.valid()
        || cache.extra.len() != cache.accumulator.extra_offsets().len()
    {
        return None;
    }
    let mut paths = HashSet::new();
    for fingerprint in &cache.extra {
        if !paths.insert(&fingerprint.path)
            || cache.accumulator.extra_offsets().get(&fingerprint.path) != Some(&fingerprint.offset)
            || !fingerprint.valid()
        {
            return None;
        }
    }
    Some(cache)
}

pub(super) fn load(request: &StatsRequest) -> Option<(PathBuf, Box<StatsAccumulator>)> {
    let cache = read(&slot(request)?, request)?;
    Some((cache.main.path, Box::new(cache.accumulator)))
}

/// A busy agent advances its transcript several times per second; rewriting a
/// multi-hundred-kilobyte slot each time is wasted I/O for an advisory cache,
/// so one slot is rewritten at most this often. Skipped progress is recovered
/// incrementally from the transcript on the next load.
const MIN_REWRITE_INTERVAL: Duration = Duration::from_secs(10);

/// What this process last wrote to a slot, so the next save can skip without
/// re-reading the slot or the lock path.
struct Written {
    owner: Owner,
    main: Fingerprint,
    extra: Vec<Fingerprint>,
    at: Instant,
    /// The slot file as this process left it. While the file still has this
    /// stamp, its contents are exactly `main`/`extra` above and need no re-read.
    stamp: Option<SlotStamp>,
}

/// Identity, size and modification time of a slot file.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SlotStamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: Option<std::time::SystemTime>,
}

impl SlotStamp {
    fn of(file: &std::fs::File) -> Option<Self> {
        let identity = ilium_platform::file_identity::identity(file).ok()?;
        let metadata = file.metadata().ok()?;
        Some(Self {
            device: identity.device,
            inode: identity.inode,
            length: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn current(path: &Path) -> Option<Self> {
        Self::of(&ilium_platform::secure_fs::open_regular_file(path).ok()?)
    }
}

fn written_slots() -> &'static Mutex<HashMap<PathBuf, Written>> {
    static SLOTS_WRITTEN: OnceLock<Mutex<HashMap<PathBuf, Written>>> = OnceLock::new();
    SLOTS_WRITTEN.get_or_init(Default::default)
}

fn ensured_directories() -> &'static Mutex<HashSet<PathBuf>> {
    static ENSURED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    ENSURED.get_or_init(Default::default)
}

/// Creates the slot directory once per process; `force` re-creates it after a
/// failed open (the directory may have been removed meanwhile).
fn ensure_directory(parent: &Path, force: bool) -> io::Result<()> {
    let mut ensured = ensured_directories()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !force && ensured.contains(parent) {
        return Ok(());
    }
    ilium_platform::secure_fs::create_private_directory(parent)?;
    ensured.insert(parent.to_path_buf());
    Ok(())
}

fn positions_match(
    written: &Written,
    owner: &Owner,
    main: &Fingerprint,
    extra: &[Fingerprint],
) -> bool {
    written.owner == *owner
        && same_position(&written.main, main)
        && written.extra.len() == extra.len()
        && extra
            .iter()
            .all(|new| written.extra.iter().any(|old| same_position(old, new)))
}

pub(super) fn save(
    request: &StatsRequest,
    path: &Path,
    accumulator: &StatsAccumulator,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    save_at(Instant::now(), request, path, accumulator, cancelled)
}

fn save_at(
    now: Instant,
    request: &StatsRequest,
    path: &Path,
    accumulator: &StatsAccumulator,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    let destination =
        slot(request).ok_or_else(|| io::Error::other("no statistics cache directory"))?;
    let owner = Owner::from(request);
    // Rate limit before any file access: a recent write of this slot by this
    // owner means the cache is at most MIN_REWRITE_INTERVAL stale.
    let recent = written_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&destination)
        .is_some_and(|written| {
            written.owner == owner
                && now.saturating_duration_since(written.at) < MIN_REWRITE_INTERVAL
        });
    if recent {
        return Ok(());
    }
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("no statistics cache parent"))?;
    ensure_directory(parent, false)?;
    let _lock = ilium_platform::file_lock::ExclusiveFileLock::try_acquire(
        &destination.with_extension("lock"),
    )?
    .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "statistics cache slot busy"))?;
    let main = Fingerprint::capture(path, accumulator.offset())?;
    let extra = accumulator
        .extra_offsets()
        .iter()
        .map(|(path, offset)| Fingerprint::capture(path, *offset))
        .collect::<io::Result<Vec<_>>>()?;
    // Same state as this process wrote last: nothing to read or write.
    if written_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&destination)
        .is_some_and(|written| positions_match(written, &owner, &main, &extra))
    {
        return Ok(());
    }
    // When the slot is still exactly what this process wrote, compare against
    // what it wrote instead of re-reading and re-validating the whole slot.
    let remembered = written_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&destination)
        .filter(|written| written.owner == owner && written.stamp.is_some())
        .map(|written| (written.stamp, written.main.clone(), written.extra.clone()));
    let previous = match remembered {
        Some((stamp, saved_main, saved_extra)) if stamp == SlotStamp::current(&destination) => {
            Some((saved_main, saved_extra))
        }
        _ => read(&destination, request).map(|cache| (cache.main, cache.extra)),
    };
    // A stale entry here is harmless: `load` re-validates every fingerprint.
    if let Some((previous_main, previous_extra)) = previous {
        let previous = Previous {
            main: previous_main,
            extra: previous_extra,
        };
        if previous.main.device == main.device && previous.main.inode == main.inode {
            // Nothing new since the saved entry: keep it, do not rewrite it.
            let unchanged = same_position(&previous.main, &main)
                && previous.extra.len() == extra.len()
                && extra
                    .iter()
                    .all(|new| previous.extra.iter().any(|old| same_position(old, new)));
            // A writer with less progress than the saved entry must not replace it.
            let older = previous.main.offset > main.offset
                || previous.extra.iter().any(|old| {
                    extra
                        .iter()
                        .find(|new| new.path == old.path)
                        .is_none_or(|new| new.offset < old.offset)
                });
            if unchanged || older {
                return Ok(());
            }
        }
    }
    let document = CacheRef {
        version: VERSION,
        owner: owner.clone(),
        main: main.clone(),
        extra: extra.clone(),
        accumulator,
    };
    // One buffer, one write: no 8 KiB chunking of a multi-hundred-kilobyte slot.
    let bytes = serde_json::to_vec(&document).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("statistics cache exceeds size limit"));
    }
    let temporary = parent.join(format!(".statistics-{}.tmp", uuid::Uuid::new_v4()));
    let open = || {
        ilium_platform::secure_fs::private_open_options()
            .write(true)
            .create_new(true)
            .open(&temporary)
    };
    let mut output = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            ensure_directory(parent, true)?;
            open()?
        }
        other => other?,
    };
    let mut stamp = None;
    let result = (|| {
        output.write_all(&bytes)?;
        output.sync_all()?;
        if cancelled() {
            return Err(io::Error::other("statistics cache write cancelled"));
        }
        // The rename keeps inode, size and modification time.
        stamp = SlotStamp::of(&output);
        ilium_platform::secure_fs::replace_file_durably(&temporary, &destination)
    })();
    drop(output);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    } else {
        written_slots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                destination,
                Written {
                    owner,
                    main,
                    extra,
                    at: now,
                    stamp,
                },
            );
    }
    result
}

/// The positions of the slot's current entry.
struct Previous {
    main: Fingerprint,
    extra: Vec<Fingerprint>,
}

#[derive(Serialize)]
struct CacheRef<'a> {
    version: u32,
    owner: Owner,
    main: Fingerprint,
    extra: Vec<Fingerprint>,
    accumulator: &'a StatsAccumulator,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use std::time::SystemTime;

    fn base() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now)
    }

    #[test]
    fn corrupt_and_oversized_cache_entries_are_misses() {
        let home = tempfile::tempdir().unwrap();
        let request = StatsRequest {
            transcript_hint: None,
            class: ilium_core::AgentClass::Claude,
            session_id: "synthetic".into(),
            project_path: home.path().join("project"),
            home: home.path().to_path_buf(),
        };
        let path = slot(&request).unwrap();
        ilium_platform::secure_fs::create_private_directory(path.parent().unwrap()).unwrap();
        let mut file = ilium_platform::secure_fs::private_open_options()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{broken").unwrap();
        drop(file);
        assert!(load(&request).is_none());
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        drop(file);
        assert!(load(&request).is_none());
    }

    // Every save replaces the slot with a freshly renamed file, so pinning its
    // modification time to the past makes a rewrite observable without sleeping.
    fn pinned_slot_time(request: &StatsRequest) -> SystemTime {
        let pinned = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(slot(request).unwrap())
            .unwrap()
            .set_modified(pinned)
            .unwrap();
        pinned
    }

    fn slot_time(request: &StatsRequest) -> SystemTime {
        std::fs::metadata(slot(request).unwrap())
            .unwrap()
            .modified()
            .unwrap()
    }

    fn append_line(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(
            file,
            "{{\"type\":\"user\",\"message\":{{\"content\":\"{text}\"}}}}"
        )
        .unwrap();
    }

    struct Fixture {
        home: tempfile::TempDir,
        project: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                home: tempfile::tempdir().unwrap(),
                project: tempfile::tempdir().unwrap(),
            };
            std::fs::write(fixture.main_path(), b"").unwrap();
            std::fs::write(fixture.extra_path(), b"").unwrap();
            append_line(&fixture.main_path(), "main one");
            append_line(&fixture.extra_path(), "extra one");
            fixture
        }
        fn main_path(&self) -> PathBuf {
            self.project.path().join("transcript.jsonl")
        }
        fn extra_path(&self) -> PathBuf {
            self.project.path().join("subagent.jsonl")
        }
        fn request(&self) -> StatsRequest {
            StatsRequest {
                transcript_hint: None,
                class: ilium_core::AgentClass::Claude,
                session_id: "synthetic".into(),
                project_path: self.project.path().to_path_buf(),
                home: self.home.path().to_path_buf(),
            }
        }
        fn accumulator(&self) -> StatsAccumulator {
            let mut accumulator = StatsAccumulator::new(ilium_core::AgentClass::Claude);
            accumulator
                .ingest_file(&self.main_path(), |_, _, _| {})
                .unwrap();
            accumulator.ingest_extra_file(&self.extra_path()).unwrap();
            accumulator
        }
    }

    #[cfg(unix)]
    #[test]
    fn equal_offsets_do_not_rewrite_the_cache() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let accumulator = fixture.accumulator();
        save_at(
            base() + Duration::from_secs(20),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        let pinned = pinned_slot_time(&request);
        save_at(
            base() + Duration::from_secs(40),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        assert_eq!(
            slot_time(&request),
            pinned,
            "unchanged offsets must not rewrite"
        );
        let (_, loaded) = load(&request).expect("entry still valid");
        assert_eq!(loaded.offset(), accumulator.offset());
    }

    #[cfg(unix)]
    #[test]
    fn larger_main_offset_rewrites_the_cache() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let mut accumulator = fixture.accumulator();
        save_at(
            base() + Duration::from_secs(20),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        let pinned = pinned_slot_time(&request);
        append_line(&fixture.main_path(), "main two");
        accumulator
            .ingest_file(&fixture.main_path(), |_, _, _| {})
            .unwrap();
        save_at(
            base() + Duration::from_secs(40),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        assert_ne!(slot_time(&request), pinned, "larger offset must rewrite");
        let (_, loaded) = load(&request).expect("rewritten entry");
        assert_eq!(loaded.offset(), accumulator.offset());
    }

    #[cfg(unix)]
    #[test]
    fn larger_extra_offset_rewrites_the_cache() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let mut accumulator = fixture.accumulator();
        save_at(
            base() + Duration::from_secs(20),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        let pinned = pinned_slot_time(&request);
        append_line(&fixture.extra_path(), "extra two");
        accumulator
            .ingest_extra_file(&fixture.extra_path())
            .unwrap();
        save_at(
            base() + Duration::from_secs(40),
            &request,
            &fixture.main_path(),
            &accumulator,
            || false,
        )
        .unwrap();
        assert_ne!(
            slot_time(&request),
            pinned,
            "larger extra offset must rewrite"
        );
        let (_, loaded) = load(&request).expect("rewritten entry");
        assert_eq!(loaded.extra_offsets(), accumulator.extra_offsets());
    }

    #[cfg(unix)]
    #[test]
    fn smaller_offset_is_skipped() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let older = fixture.accumulator();
        append_line(&fixture.main_path(), "main two");
        let newer = fixture.accumulator();
        save_at(
            base() + Duration::from_secs(20),
            &request,
            &fixture.main_path(),
            &newer,
            || false,
        )
        .unwrap();
        let pinned = pinned_slot_time(&request);
        save_at(
            base() + Duration::from_secs(40),
            &request,
            &fixture.main_path(),
            &older,
            || false,
        )
        .unwrap();
        assert_eq!(
            slot_time(&request),
            pinned,
            "older writer must not replace newer entry"
        );
        let (_, loaded) = load(&request).expect("newer entry kept");
        assert_eq!(loaded.offset(), newer.offset());
    }

    #[cfg(unix)]
    #[test]
    fn rewrites_within_the_interval_are_skipped_and_later_ones_kept() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let mut accumulator = fixture.accumulator();
        let start = base() + Duration::from_secs(1000);
        save_at(start, &request, &fixture.main_path(), &accumulator, || {
            false
        })
        .unwrap();
        let pinned = pinned_slot_time(&request);
        append_line(&fixture.main_path(), "main two");
        accumulator
            .ingest_file(&fixture.main_path(), |_, _, _| {})
            .unwrap();
        let soon = start + MIN_REWRITE_INTERVAL - Duration::from_secs(1);
        save_at(soon, &request, &fixture.main_path(), &accumulator, || false).unwrap();
        assert_eq!(slot_time(&request), pinned, "rate limit must skip");
        let later = start + MIN_REWRITE_INTERVAL;
        save_at(later, &request, &fixture.main_path(), &accumulator, || {
            false
        })
        .unwrap();
        assert_ne!(slot_time(&request), pinned, "latest state must be flushed");
        let (_, loaded) = load(&request).expect("flushed entry");
        assert_eq!(loaded.offset(), accumulator.offset());
    }

    #[cfg(unix)]
    #[test]
    fn a_slot_changed_by_another_writer_is_reread_before_replacing_it() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let older = fixture.accumulator();
        append_line(&fixture.main_path(), "main two");
        let newer = fixture.accumulator();
        let start = base() + Duration::from_secs(3000);
        save_at(start, &request, &fixture.main_path(), &newer, || false).unwrap();
        let pinned = pinned_slot_time(&request);
        // Pretend this process last wrote the older state and that the file has
        // changed since (another writer): the remembered positions must not be
        // trusted, the newer entry on disk must be read and kept.
        {
            let destination = slot(&request).unwrap();
            let mut slots = written_slots().lock().unwrap();
            let written = slots.get_mut(&destination).unwrap();
            written.main = Fingerprint::capture(&fixture.main_path(), older.offset()).unwrap();
            written.stamp = written.stamp.map(|stamp| SlotStamp {
                inode: stamp.inode.wrapping_add(1),
                ..stamp
            });
        }
        let later = start + MIN_REWRITE_INTERVAL * 2;
        save_at(later, &request, &fixture.main_path(), &older, || false).unwrap();
        assert_eq!(
            slot_time(&request),
            pinned,
            "older writer must not replace another writer's newer entry"
        );
        let (_, loaded) = load(&request).expect("newer entry kept");
        assert_eq!(loaded.offset(), newer.offset());
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_state_is_not_reread_from_the_slot() {
        let fixture = Fixture::new();
        let request = fixture.request();
        let accumulator = fixture.accumulator();
        let start = base() + Duration::from_secs(2000);
        save_at(start, &request, &fixture.main_path(), &accumulator, || {
            false
        })
        .unwrap();
        std::fs::remove_file(slot(&request).unwrap()).unwrap();
        let later = start + MIN_REWRITE_INTERVAL * 2;
        save_at(later, &request, &fixture.main_path(), &accumulator, || {
            false
        })
        .unwrap();
        assert!(
            !slot(&request).unwrap().exists(),
            "remembered identical state must not touch the slot"
        );
    }
}
