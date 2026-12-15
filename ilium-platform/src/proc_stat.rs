//! One-read access to Linux `/proc/<pid>/stat` and `/proc/<pid>/cmdline`.
//!
//! Every process-identity check in the server and client ends in one of these
//! two files, many times a second with dozens of panes. `read_to_string` costs
//! an `fstat` plus a probing read loop that doubles its buffer (about ten
//! system calls per `stat`); a `stat` record is a few hundred bytes (the
//! command name is capped at 16 bytes by the kernel), and procfs renders the
//! whole record in one `read(2)` when the buffer is large enough. So the file
//! is read once into a fixed stack buffer, and only a completely filled buffer
//! falls back to growing (which a real `stat` record never does).
//!
//! The parser works on bytes, not UTF-8: the command name is arbitrary bytes
//! and must not turn a valid record into an error.

use std::fs::File;
use std::io::{self, Read};

/// Stack buffer for one `stat` read. A `stat` record is about 300 bytes.
const STAT_BUFFER_BYTES: usize = 4096;
/// Stack buffer for one `cmdline` read; longer argument lists grow.
const COMMAND_LINE_BUFFER_BYTES: usize = 4096;

/// The `stat` fields ilium's identity proofs use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcStat {
    /// One-letter kernel state (`R`, `S`, `Z`, `X`, ...).
    pub(crate) state: char,
    pub(crate) parent_id: u32,
    pub(crate) session_id: u32,
    /// Birth time in clock ticks since boot; with the PID, a process instance.
    pub(crate) start_ticks: u64,
}

impl ProcStat {
    /// Zombie (`Z`) or dead (`X`): the process has exited.
    pub(crate) fn has_exited(&self) -> bool {
        matches!(self.state, 'Z' | 'X')
    }
}

/// Reads and parses `/proc/<process_id>/stat` with one `read(2)`.
pub(crate) fn read_stat(process_id: u32) -> io::Result<ProcStat> {
    let file = File::open(format!("/proc/{process_id}/stat"))?;
    with_contents::<STAT_BUFFER_BYTES, _>(file, |bytes| parse_stat(bytes).map(|(stat, _)| stat))
}

/// Parses an already opened `stat` file, also returning the kernel command
/// name (`comm`), lossily decoded the way sysinfo decodes it.
pub(crate) fn read_stat_with_name_from(file: File) -> io::Result<(ProcStat, String)> {
    with_contents::<STAT_BUFFER_BYTES, _>(file, |bytes| {
        parse_stat(bytes).map(|(stat, name)| (stat, String::from_utf8_lossy(name).into_owned()))
    })
}

/// Reads an already opened `cmdline` file and splits it the way sysinfo 0.39
/// does on Linux (NUL separated, each argument ASCII-trimmed, empty arguments
/// dropped), so argv-based agent matching sees the same arguments whichever
/// reader produced them.
pub(crate) fn read_command_line_from(file: File) -> io::Result<Vec<std::ffi::OsString>> {
    with_contents::<COMMAND_LINE_BUFFER_BYTES, _>(file, |bytes| Ok(split_command_line(bytes)))
}

/// Reads the whole file, using one `read(2)` into a stack buffer when it fits.
///
/// A short read is treated as end of file. That holds for procfs `stat` and
/// `cmdline`, which render their full content into any buffer large enough to
/// hold it; a buffer filled to the brim might be truncated, so only then is
/// the rest read with a growing buffer.
fn with_contents<const BUFFER_BYTES: usize, R>(
    mut file: File,
    parse: impl FnOnce(&[u8]) -> io::Result<R>,
) -> io::Result<R> {
    let mut buffer = [0_u8; BUFFER_BYTES];
    let length = loop {
        match file.read(&mut buffer) {
            Ok(length) => break length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    };
    if length < buffer.len() {
        return parse(&buffer[..length]);
    }
    let mut grown = buffer.to_vec();
    file.read_to_end(&mut grown)?;
    parse(&grown)
}

/// Parses a `stat` record, returning the fields and the raw command name.
///
/// `comm` is parenthesized and may itself contain spaces and `)`, so the
/// fields start after the *last* `") "`.
pub(crate) fn parse_stat(bytes: &[u8]) -> io::Result<(ProcStat, &[u8])> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed proc stat");
    let name_end = bytes
        .windows(2)
        .rposition(|pair| pair == b") ")
        .ok_or_else(malformed)?;
    let name_start = bytes
        .iter()
        .position(|byte| *byte == b'(')
        .filter(|start| *start < name_end)
        .ok_or_else(malformed)?;
    let name = &bytes[name_start + 1..name_end];
    let mut fields = bytes[name_end + 2..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let mut next = || {
        fields
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short proc stat"))
    };
    let state = next()?
        .first()
        .map(|byte| char::from(*byte))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing proc state"))?;
    let parent_id = parse_number::<u32>(next()?)?;
    let _process_group = next()?;
    let session_id = parse_number::<u32>(next()?)?;
    // Fields 4..=18 (tty through itrealvalue) are not needed.
    for _ in 4..19 {
        next()?;
    }
    let start_ticks = parse_number::<u64>(next()?)?;
    Ok((
        ProcStat {
            state,
            parent_id,
            session_id,
            start_ticks,
        },
        name,
    ))
}

fn parse_number<T: std::str::FromStr>(field: &[u8]) -> io::Result<T> {
    std::str::from_utf8(field)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid proc stat integer"))
}

fn split_command_line(bytes: &[u8]) -> Vec<std::ffi::OsString> {
    use std::os::unix::ffi::OsStrExt;
    bytes
        .split(|byte| *byte == 0)
        .map(<[u8]>::trim_ascii)
        .filter(|argument| !argument.is_empty())
        .map(|argument| std::ffi::OsStr::from_bytes(argument).to_os_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_handles_parenthesized_and_non_utf8_command_names() {
        let stat = b"42 (a strange ) name) S 10 11 12 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 12345 0";
        let (parsed, name) = parse_stat(stat).expect("parse stat");
        assert_eq!(parsed.state, 'S');
        assert_eq!(parsed.parent_id, 10);
        assert_eq!(parsed.session_id, 12);
        assert_eq!(parsed.start_ticks, 12345);
        assert_eq!(name, b"a strange ) name");

        let non_utf8 = b"7 (\xff\xfe) Z 1 7 7 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 99 0\n";
        let (parsed, name) = parse_stat(non_utf8).expect("non-UTF-8 comm is valid");
        assert!(parsed.has_exited());
        assert_eq!(parsed.start_ticks, 99);
        assert_eq!(name, b"\xff\xfe");
    }

    #[test]
    fn parser_rejects_truncated_records() {
        assert!(parse_stat(b"").is_err());
        assert!(parse_stat(b"42 (name) S 10 11").is_err());
        assert!(parse_stat(b"42 name S 10 11 12").is_err());
    }

    #[test]
    fn command_line_split_matches_sysinfo() {
        let split = split_command_line(b"/bin/sh\0 -c \0\0codex --yolo\0");
        assert_eq!(split, vec!["/bin/sh", "-c", "codex --yolo"]);
        assert!(split_command_line(b"").is_empty());
    }

    #[test]
    fn reads_this_process_in_one_pass() {
        let own = read_stat(std::process::id()).expect("read own stat");
        assert!(!own.has_exited());
        assert!(own.start_ticks > 0);
        let file = File::open("/proc/self/cmdline").expect("open own cmdline");
        assert!(!read_command_line_from(file)
            .expect("read own cmdline")
            .is_empty());
    }

    #[test]
    fn a_full_buffer_falls_back_to_reading_the_rest() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("long");
        let content = vec![b'a'; STAT_BUFFER_BYTES * 2 + 3];
        std::fs::write(&path, &content).expect("write long file");
        let length = with_contents::<STAT_BUFFER_BYTES, _>(
            File::open(&path).expect("open long file"),
            |bytes| Ok(bytes.len()),
        )
        .expect("read long file");
        assert_eq!(length, content.len());
    }
}
