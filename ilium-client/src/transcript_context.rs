//! Extracts a bounded, chronological LLM context from supported coding-agent
//! transcripts. The provider-specific JSONL shapes stay contained here;
//! `session_naming` only sees typed user, assistant, and tool-output entries.
//!
//! Each entry kind keeps its earliest entries pinned plus its own recent
//! window; when the window evicts something, a synthetic marker entry
//! records how many were dropped so a long session doesn't read as
//! continuous when it isn't. Actual character clipping belongs to
//! `crate::naming`, the shared LLM-boundary module, so every dynamic
//! session-title field follows one rule.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::Path;

use ilium_agent_session::{genuine_request_text, is_codex_injected_message};
use ilium_core::AgentClass;
use serde::Serialize;
use serde_json::Value;

/// The most recent entries retained independently for each semantic kind.
/// Kept generous -- a retitle/restructure decision benefits from seeing
/// enough of the actual back-and-forth to tell what the session is really
/// about, not just its most recent couple of turns.
pub const RECENT_ENTRY_COUNT_PER_KIND: usize = 15;

/// The earliest entries retained independently for each semantic kind,
/// pinned for the life of the transcript read and never evicted by later
/// activity. A long session's original request is what best answers "what
/// is this session about in general" -- naming a pane after only its most
/// recent turns describes whatever it happened to be doing last, not what
/// it was for. Without this, a session past `RECENT_ENTRY_COUNT_PER_KIND`
/// user turns would lose the opening request entirely, leaving only
/// recent, specific activity to title from.
pub const EARLIEST_ENTRY_COUNT_PER_KIND: usize = 3;

/// One transcript item with an explicit role so the title model never has to
/// infer whether a JSONL fragment came from the user, the agent, or a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptEntryKind {
    User,
    Assistant,
    Tool,
}

impl TranscriptEntryKind {
    pub const fn prompt_label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// One plain-text transcript entry in original chronological order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub kind: TranscriptEntryKind,
    pub content: String,
}

#[derive(Debug)]
struct SequencedEntry {
    sequence: u64,
    entry: TranscriptEntry,
}

/// One kind's retained entries: the first `EARLIEST_ENTRY_COUNT_PER_KIND`
/// ever seen, pinned permanently, plus a separate rolling window of the
/// latest `RECENT_ENTRY_COUNT_PER_KIND`. The two never overlap -- an entry
/// lands in `earliest` only while it isn't yet full, and every later entry
/// goes to `recent` instead, so a short transcript's entries all end up in
/// `earliest` without ever being double-counted in `recent`.
#[derive(Debug)]
struct KindEntries {
    earliest: VecDeque<SequencedEntry>,
    recent: VecDeque<SequencedEntry>,
    dropped_count: usize,
    earliest_cap: usize,
    recent_cap: usize,
}

impl Default for KindEntries {
    fn default() -> Self {
        Self::with_caps(EARLIEST_ENTRY_COUNT_PER_KIND, RECENT_ENTRY_COUNT_PER_KIND)
    }
}

impl KindEntries {
    fn with_caps(earliest_cap: usize, recent_cap: usize) -> Self {
        Self {
            earliest: VecDeque::new(),
            recent: VecDeque::new(),
            dropped_count: 0,
            earliest_cap,
            recent_cap,
        }
    }

    fn push(&mut self, sequence: u64, entry: TranscriptEntry) {
        if self.earliest.len() < self.earliest_cap {
            self.earliest.push_back(SequencedEntry { sequence, entry });
            return;
        }
        if self.recent.len() == self.recent_cap {
            self.recent.pop_front();
            self.dropped_count += 1;
        }
        self.recent.push_back(SequencedEntry { sequence, entry });
    }

    /// Earliest entries, then -- if any recent entries were evicted -- a
    /// synthetic marker entry naming exactly how many, then the surviving
    /// recent window. The marker's sequence sits strictly between the last
    /// earliest entry and the first recent one: `dropped_count > 0` only
    /// once `recent` has received `RECENT_ENTRY_COUNT_PER_KIND + 1` pushes
    /// of this kind, so the first surviving recent entry's sequence is at
    /// least two past the last earliest entry's, leaving room.
    fn into_entries(self) -> impl Iterator<Item = SequencedEntry> {
        let gap_marker = (self.dropped_count > 0 && !self.earliest.is_empty()).then(|| {
            let last_earliest = self
                .earliest
                .back()
                .expect("dropped_count > 0 implies earliest filled before recent started evicting");
            SequencedEntry {
                sequence: last_earliest.sequence + 1,
                entry: TranscriptEntry {
                    kind: last_earliest.entry.kind,
                    content: ilium_prompts::render_value("naming/transcript_context/v0-earlier-v1-entries-omitted", &serde_json::json!({"v0": (self.dropped_count).to_string(), "v1": (last_earliest.entry.kind.prompt_label()).to_string()})),
                },
            }
        });
        self.earliest
            .into_iter()
            .chain(gap_marker)
            .chain(self.recent)
    }
}

/// Three bounded per-kind queues preserve both the opening and the recent
/// context from every role while the transcript is streamed. Only the final
/// merge allocates the combined list.
#[derive(Debug, Default)]
struct RecentEntries {
    next_sequence: u64,
    user: KindEntries,
    assistant: KindEntries,
    tool: KindEntries,
}

impl RecentEntries {
    /// Keeps the newest `user_cap` user entries with no pinned earliest ones
    /// and so no gap marker, while assistant and tool entries keep the usual
    /// small windows.
    fn with_user_cap(user_cap: usize) -> Self {
        Self {
            user: KindEntries::with_caps(0, user_cap),
            ..Self::default()
        }
    }

    fn push(&mut self, kind: TranscriptEntryKind, content: impl Into<String>) {
        let content = content.into();
        let content = content.trim();
        if content.is_empty() {
            return;
        }

        let queue = match kind {
            TranscriptEntryKind::User => &mut self.user,
            TranscriptEntryKind::Assistant => &mut self.assistant,
            TranscriptEntryKind::Tool => &mut self.tool,
        };
        queue.push(
            self.next_sequence,
            TranscriptEntry {
                kind,
                content: content.to_string(),
            },
        );
        self.next_sequence = self.next_sequence.wrapping_add(1);
    }

    fn finish(self) -> Vec<TranscriptEntry> {
        let mut entries: Vec<SequencedEntry> = self
            .user
            .into_entries()
            .chain(self.assistant.into_entries())
            .chain(self.tool.into_entries())
            .collect();
        entries.sort_unstable_by_key(|entry| entry.sequence);
        entries.into_iter().map(|entry| entry.entry).collect()
    }
}

/// Reads one project-verified transcript and returns recent user messages,
/// assistant answers, and textual tool outputs in chronological order.
/// Unknown agents have no verified transcript format and therefore return an
/// empty list without touching the filesystem.
pub fn recent_transcript_entries(
    class: &AgentClass,
    transcript_path: &Path,
) -> anyhow::Result<Vec<TranscriptEntry>> {
    if matches!(class, AgentClass::Other(_)) {
        return Ok(Vec::new());
    }
    if matches!(class, AgentClass::Antigravity) {
        return antigravity_recent_entries(transcript_path);
    }

    let file = std::fs::File::open(transcript_path)?;
    // A malformed UTF-8/JSON line must not hide every later valid transcript
    // entry. `read_line` consumes the bad bytes before reporting the error.
    #[allow(clippy::lines_filter_map_ok)]
    let lines = BufReader::new(file).lines().filter_map(Result::ok);
    Ok(extract_transcript_entries(class, lines))
}

/// Every user prompt of one verified transcript, oldest first, capped at the
/// newest `max_prompts`. Unlike [`recent_user_prompts`] it keeps no gap
/// markers, so the result is safe to browse as a prompt history. Agents
/// without a JSONL user stream (Antigravity, unknown) return an empty list.
pub fn user_prompt_history(
    class: &AgentClass,
    transcript_path: &Path,
    max_prompts: usize,
) -> anyhow::Result<Vec<String>> {
    Ok(read_user_prompts(class, transcript_path, 0, max_prompts)?.prompts)
}

/// The user's home directory never changes within a client run; resolving it
/// reads the environment and the passwd database, so do it once.
pub(crate) fn cached_home_dir() -> Option<std::path::PathBuf> {
    static HOME: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()))
        .clone()
}

/// Prompts read from a transcript, and where the next read should resume.
#[derive(Debug, PartialEq, Eq)]
pub struct PromptRead {
    pub prompts: Vec<String>,
    /// Byte offset just past the last complete line consumed.
    pub next_offset: u64,
    /// `true`: `prompts` is the whole history (replace what is known);
    /// `false`: `prompts` are only those appended since `from_offset`.
    pub replace: bool,
}

/// Reference reader: forward-only, resuming at `from_offset` only for Claude.
/// Codex always starts at byte 0 (its event and response records are
/// deduplicated across the whole stream). Production uses
/// [`read_user_prompts_with_cursor`], which returns the same prompts with far
/// less work; this one is the Claude path and the oracle the Codex results
/// are tested against.
fn read_user_prompts_forward(
    class: &AgentClass,
    transcript_path: &Path,
    from_offset: u64,
    max_prompts: usize,
    allow_incremental: bool,
) -> anyhow::Result<PromptRead> {
    use std::io::{BufRead, Seek, SeekFrom};

    if !matches!(class, AgentClass::Claude | AgentClass::Codex) {
        return Ok(PromptRead {
            prompts: Vec::new(),
            next_offset: 0,
            replace: true,
        });
    }
    let mut file = std::fs::File::open(transcript_path)?;
    let length = file.metadata()?.len();
    let incremental = matches!(class, AgentClass::Claude)
        && from_offset > 0
        && from_offset <= length
        && allow_incremental;
    let start = if incremental { from_offset } else { 0 };
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut offset = start;
    let mut buffer = Vec::new();
    let mut read_error = None;
    let lines = std::iter::from_fn(|| {
        buffer.clear();
        let read = match reader.read_until(b'\n', &mut buffer) {
            Ok(read) => read,
            Err(error) => {
                read_error = Some(error);
                return None;
            }
        };
        // A line still being written has no terminator yet: leave it for the
        // next read instead of parsing half of it.
        if read == 0 || buffer.last() != Some(&b'\n') {
            return None;
        }
        offset += read as u64;
        Some(String::from_utf8_lossy(&buffer).into_owned())
    });
    let recent = RecentEntries::with_user_cap(max_prompts.max(1));
    let entries = match class {
        AgentClass::Claude => claude_entries_into(lines, recent),
        _ => codex_entries_into(lines, recent),
    };
    if let Some(error) = read_error {
        return Err(error.into());
    }
    let mut prompts: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry.kind == TranscriptEntryKind::User)
        .map(|entry| ilium_agent_session::unwrap_claude_command(&entry.content))
        .collect();
    if prompts.len() > max_prompts {
        prompts.drain(..prompts.len() - max_prompts);
    }
    Ok(PromptRead {
        prompts,
        next_offset: offset,
        replace: !incremental,
    })
}

/// Identity, length and modification time of one transcript, as last read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl FileStamp {
    fn read(metadata: &std::fs::Metadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino())
            },
        }
    }

    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.identity == other.identity
        }
        #[cfg(not(unix))]
        {
            self.created.is_some() && self.created == other.created
        }
    }
}

/// What a Codex transcript has contributed to the prompt history so far: the
/// newest `cap` user prompts of each of the two user-turn record shapes, the
/// shape preference, and where the next record starts. Feeding the records of
/// a file in order, from either end, yields exactly what
/// `codex_entries_into` yields for the whole file.
#[derive(Debug)]
struct CodexPromptState {
    cap: usize,
    /// Byte offset just past the last complete line consumed.
    offset: u64,
    event: VecDeque<String>,
    response: VecDeque<String>,
    /// Once a genuine `response_item` user turn exists the complete response
    /// stream replaces the event stream, so duplicate event records cannot
    /// evict genuine user turns.
    has_response: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexUserRecord {
    Event,
    Response,
}

impl CodexPromptState {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            offset: 0,
            event: VecDeque::new(),
            response: VecDeque::new(),
            has_response: false,
        }
    }

    /// Feeds one complete record in file order.
    fn push_line(&mut self, line: &[u8]) {
        let Some((kind, text)) = codex_user_record(line) else {
            return;
        };
        let (queue, flag) = match kind {
            CodexUserRecord::Event => (&mut self.event, None),
            CodexUserRecord::Response => (&mut self.response, Some(&mut self.has_response)),
        };
        if queue.len() == self.cap {
            queue.pop_front();
        }
        queue.push_back(text);
        if let Some(flag) = flag {
            *flag = true;
        }
    }

    fn prompts(&self) -> Vec<String> {
        let queue = if self.has_response {
            &self.response
        } else {
            &self.event
        };
        queue
            .iter()
            .map(|content| ilium_agent_session::unwrap_claude_command(content))
            .collect()
    }
}

/// The user prompt a Codex record carries, if any. Cheap byte tests reject the
/// overwhelming majority of records (tool calls, outputs, reasoning) before
/// any JSON is parsed or any `String` is allocated.
fn codex_user_record(line: &[u8]) -> Option<(CodexUserRecord, String)> {
    let text = match std::str::from_utf8(line) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) => String::from_utf8_lossy(line),
    };
    // `event_msg` user turns carry the payload type `user_message`;
    // `response_item` user turns carry `"role":"user"`.
    if !text.contains("\"user_message\"") && !text.contains("\"user\"") {
        return None;
    }
    let entry: Value = serde_json::from_str(&text).ok()?;
    let payload = entry.get("payload")?;
    let kind = match entry.get("type").and_then(Value::as_str)? {
        "event_msg" if payload.get("type").and_then(Value::as_str) == Some("user_message") => {
            CodexUserRecord::Event
        }
        "response_item"
            if payload.get("type").and_then(Value::as_str) == Some("message")
                && payload.get("role").and_then(Value::as_str) == Some("user") =>
        {
            CodexUserRecord::Response
        }
        _ => return None,
    };
    let message = genuine_request_text(&AgentClass::Codex, &entry)?;
    let message = message.trim();
    (!message.is_empty()).then(|| (kind, message.to_string()))
}

/// What one transcript's earlier reads already established, so the next read
/// can skip the file, resume where the last one stopped, or restart.
#[derive(Debug, Default)]
pub struct PromptCursor {
    stamp: Option<FileStamp>,
    codex: Option<CodexPromptState>,
    /// Shared-watcher tokens taken just before the read that produced
    /// `stamp`; while they say "unchanged" the next read can be skipped
    /// without even a `stat`.
    watch: crate::transcript_watch::WatchStamp,
    /// Tests inject a private watcher here instead of the client-wide one.
    #[cfg(test)]
    watch_override: Option<ilium_platform::file_watch::FileWatchHandle>,
    /// Bytes read from the transcript by every read through this cursor.
    pub bytes_read: u64,
}

impl PromptCursor {
    fn begin_watch(&self) -> crate::transcript_watch::WatchStamp {
        #[cfg(test)]
        if let Some(handle) = &self.watch_override {
            return crate::transcript_watch::WatchStamp::with_handle(Some(handle.clone()));
        }
        crate::transcript_watch::WatchStamp::begin()
    }

    /// Whether a transcript of `length` bytes whose stamp matches the cached
    /// one needs no read at all for this request.
    fn resumable(&self, codex: bool, from_offset: u64, max_prompts: usize, length: u64) -> bool {
        if codex {
            self.codex
                .as_ref()
                .is_some_and(|state| state.cap == max_prompts && state.offset == from_offset)
        } else {
            from_offset > 0 && from_offset <= length
        }
    }

    /// Whether the shared transcript watcher vouches that `transcript_path`
    /// has not changed since this cursor's last successful read, so a read
    /// with these arguments would return nothing new. Callers may then skip
    /// the read (and its `stat`) entirely; `false` means "read as before".
    pub fn unchanged_by_watch(
        &self,
        class: &AgentClass,
        transcript_path: &Path,
        from_offset: u64,
        max_prompts: usize,
    ) -> bool {
        let Some(stamp) = self.stamp.as_ref() else {
            return false;
        };
        let codex = match class {
            AgentClass::Codex => true,
            AgentClass::Claude => false,
            _ => return false,
        };
        self.watch.covers(transcript_path)
            && self.resumable(codex, from_offset, max_prompts.max(1), stamp.length)
            && self.watch.unchanged()
    }
}

const BACKWARD_BLOCK_BYTES: u64 = 1024 * 1024;

fn read_block(
    file: &mut std::fs::File,
    start: u64,
    end: u64,
    bytes_read: &mut u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(start))?;
    let mut block = vec![0; (end - start) as usize];
    file.read_exact(&mut block)?;
    *bytes_read += end - start;
    Ok(block)
}

/// Builds the state of a whole Codex transcript by scanning from its end in
/// blocks, and stops once `cap` genuine response-item user turns are found
/// (older turns can then neither change the answer nor matter to later
/// appends). Equal to feeding every line forward.
fn codex_state_from_end(
    file: &mut std::fs::File,
    length: u64,
    cap: usize,
    block_bytes: u64,
    bytes_read: &mut u64,
) -> std::io::Result<CodexPromptState> {
    let mut state = CodexPromptState::new(cap);
    // A line still being written has no terminator yet: it is not consumed.
    let mut probe_end = length;
    let consumed_end = loop {
        if probe_end == 0 {
            break 0;
        }
        let start = probe_end.saturating_sub(block_bytes);
        let block = read_block(file, start, probe_end, bytes_read)?;
        if let Some(position) = block.iter().rposition(|byte| *byte == b'\n') {
            break start + position as u64 + 1;
        }
        probe_end = start;
    };
    state.offset = consumed_end;

    let mut event_newest_first: Vec<String> = Vec::new();
    let mut response_newest_first: Vec<String> = Vec::new();
    let mut end = consumed_end;
    // Head of the earliest line seen so far, whose start lies in an earlier block.
    let mut pending: Vec<u8> = Vec::new();
    'blocks: while end > 0 {
        let start = end.saturating_sub(block_bytes);
        let mut data = read_block(file, start, end, bytes_read)?;
        data.extend_from_slice(&pending);
        let lines_from = if start > 0 {
            match data.iter().position(|byte| *byte == b'\n') {
                Some(first_newline) => {
                    pending = data[..first_newline].to_vec();
                    first_newline + 1
                }
                None => {
                    pending = data;
                    end = start;
                    continue;
                }
            }
        } else {
            pending.clear();
            0
        };
        let mut region = &data[lines_from..];
        loop {
            let line_start = region
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |position| position + 1);
            if let Some((kind, text)) = codex_user_record(&region[line_start..]) {
                let found = match kind {
                    CodexUserRecord::Event => &mut event_newest_first,
                    CodexUserRecord::Response => &mut response_newest_first,
                };
                if found.len() < cap {
                    found.push(text);
                }
                if response_newest_first.len() >= cap {
                    break 'blocks;
                }
            }
            if line_start == 0 {
                break;
            }
            region = &region[..line_start - 1];
        }
        end = start;
    }
    state.has_response = !response_newest_first.is_empty();
    state.event = event_newest_first.into_iter().rev().collect();
    state.response = response_newest_first.into_iter().rev().collect();
    Ok(state)
}

/// Feeds the complete lines from `state.offset` to the end of the file.
fn feed_codex_forward(
    file: &mut std::fs::File,
    state: &mut CodexPromptState,
    bytes_read: &mut u64,
) -> std::io::Result<()> {
    use std::io::{BufRead, Seek, SeekFrom};
    file.seek(SeekFrom::Start(state.offset))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer)?;
        *bytes_read += read as u64;
        // A line still being written has no terminator yet: leave it for the
        // next read instead of parsing half of it.
        if read == 0 || buffer.last() != Some(&b'\n') {
            return Ok(());
        }
        state.offset += read as u64;
        state.push_line(&buffer);
    }
}

fn unchanged_read(from_offset: u64) -> PromptRead {
    PromptRead {
        prompts: Vec::new(),
        next_offset: from_offset,
        replace: false,
    }
}

/// Reads user prompts without redoing earlier work.
///
/// * A transcript whose identity, length and modification time match the
///   previous read is not opened again: nothing changed.
/// * Claude resumes at `from_offset` (a value earlier returned as
///   `next_offset`) while the file is the same one and has not shrunk.
/// * Codex keeps its parser state in `cursor` and parses only the appended
///   lines; its first read scans backwards from the end until the newest
///   `max_prompts` prompts are known. A replaced or truncated file restarts.
///
/// Whenever the Codex history changed, `replace` is set and `prompts` is the
/// whole newest-`max_prompts` list, equal to what a full forward read returns.
pub fn read_user_prompts_with_cursor(
    class: &AgentClass,
    transcript_path: &Path,
    from_offset: u64,
    max_prompts: usize,
    cursor: &mut PromptCursor,
) -> anyhow::Result<PromptRead> {
    if !matches!(class, AgentClass::Claude | AgentClass::Codex) {
        return Ok(PromptRead {
            prompts: Vec::new(),
            next_offset: 0,
            replace: true,
        });
    }
    let max_prompts = max_prompts.max(1);
    let codex = matches!(class, AgentClass::Codex);
    // The shared watcher saw no write since the last read: not even a `stat`.
    if cursor.unchanged_by_watch(class, transcript_path, from_offset, max_prompts) {
        return Ok(unchanged_read(from_offset));
    }
    // Watch before the `stat` and the read, so a write after this point is
    // reported to the next call.
    let mut watch = cursor.begin_watch();
    watch.file(transcript_path);
    // The one `stat` that lets an idle transcript cost nothing more.
    let observed = match std::fs::metadata(transcript_path) {
        Ok(metadata) => FileStamp::read(&metadata),
        Err(error) => {
            cursor.watch = Default::default();
            return Err(error.into());
        }
    };
    if cursor.stamp.as_ref() == Some(&observed)
        && cursor.resumable(codex, from_offset, max_prompts, observed.length)
    {
        cursor.watch = watch;
        return Ok(unchanged_read(from_offset));
    }
    if !codex {
        let stamp_allows = cursor.stamp.as_ref().is_none_or(|previous| {
            previous.same_file(&observed) && observed.length >= previous.length
        });
        let read = read_user_prompts_forward(
            class,
            transcript_path,
            from_offset,
            max_prompts,
            stamp_allows,
        );
        cursor.stamp = read.is_ok().then_some(observed);
        cursor.watch = if read.is_ok() {
            watch
        } else {
            Default::default()
        };
        if let Ok(read) = &read {
            cursor.bytes_read +=
                read.next_offset
                    .saturating_sub(if read.replace { 0 } else { from_offset });
        }
        return read;
    }

    let mut file = std::fs::File::open(transcript_path)?;
    let stamp = FileStamp::read(&file.metadata()?);
    let continues = cursor.codex.as_ref().is_some_and(|state| {
        state.cap == max_prompts
            && state.offset <= stamp.length
            && cursor.stamp.as_ref().is_some_and(|previous| {
                previous.same_file(&stamp) && stamp.length >= previous.length
            })
    });
    let mut bytes_read = 0;
    let outcome = if let Some(state) = cursor.codex.as_mut().filter(|_| continues) {
        let before = state.prompts();
        feed_codex_forward(&mut file, state, &mut bytes_read).map(|()| {
            let after = state.prompts();
            let next_offset = state.offset;
            if after == before {
                unchanged_read(next_offset)
            } else {
                PromptRead {
                    prompts: after,
                    next_offset,
                    replace: true,
                }
            }
        })
    } else {
        codex_state_from_end(
            &mut file,
            stamp.length,
            max_prompts,
            BACKWARD_BLOCK_BYTES,
            &mut bytes_read,
        )
        .map(|state| {
            let read = PromptRead {
                prompts: state.prompts(),
                next_offset: state.offset,
                replace: true,
            };
            cursor.codex = Some(state);
            read
        })
    };
    cursor.bytes_read += bytes_read;
    match outcome {
        Ok(read) => {
            cursor.stamp = Some(stamp);
            cursor.watch = watch;
            Ok(read)
        }
        Err(error) => {
            cursor.stamp = None;
            cursor.codex = None;
            cursor.watch = Default::default();
            Err(error.into())
        }
    }
}

/// Reads user prompts with no earlier knowledge of the transcript, resuming a
/// Claude transcript at `from_offset`.
pub fn read_user_prompts(
    class: &AgentClass,
    transcript_path: &Path,
    from_offset: u64,
    max_prompts: usize,
) -> anyhow::Result<PromptRead> {
    read_user_prompts_with_cursor(
        class,
        transcript_path,
        from_offset,
        max_prompts,
        &mut PromptCursor::default(),
    )
}

/// Compatibility-shaped projection used by project restructuring, which only
/// asks for user-authored intent. Session retitling consumes the full typed
/// stream through `recent_transcript_entries`.
pub fn recent_user_prompts(
    class: &AgentClass,
    transcript_path: &Path,
) -> anyhow::Result<Vec<String>> {
    Ok(recent_transcript_entries(class, transcript_path)?
        .into_iter()
        .filter(|entry| entry.kind == TranscriptEntryKind::User)
        .map(|entry| entry.content)
        .collect())
}

pub(crate) fn extract_transcript_entries(
    class: &AgentClass,
    lines: impl Iterator<Item = String>,
) -> Vec<TranscriptEntry> {
    match class {
        AgentClass::Claude => claude_entries(lines),
        AgentClass::Codex => codex_entries(lines),
        AgentClass::Antigravity | AgentClass::Other(_) => Vec::new(),
    }
}

/// Claude stores genuine user prompts as string content, assistant replies as
/// `text` blocks, and tool results as array-valued user content. Thinking and
/// tool-use request blocks are deliberately excluded: they are neither an
/// answer shown to the user nor tool output.
fn claude_entries(lines: impl Iterator<Item = String>) -> Vec<TranscriptEntry> {
    claude_entries_into(lines, RecentEntries::default())
}

fn claude_entries_into(
    lines: impl Iterator<Item = String>,
    mut recent: RecentEntries,
) -> Vec<TranscriptEntry> {
    for entry in lines.filter_map(|line| serde_json::from_str::<Value>(&line).ok()) {
        if entry
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("user") => match message.get("content") {
                Some(Value::String(_)) => {
                    if let Some(content) = genuine_request_text(&AgentClass::Claude, &entry) {
                        recent.push(TranscriptEntryKind::User, content);
                    }
                }
                Some(Value::Array(items)) => {
                    for item in items {
                        if item.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        if let Some(content) = textual_value(item.get("content")) {
                            recent.push(TranscriptEntryKind::Tool, content);
                        }
                    }
                }
                Some(_) | None => {}
            },
            Some("assistant") => {
                if let Some(content) = assistant_content(message.get("content")) {
                    recent.push(TranscriptEntryKind::Assistant, content);
                }
            }
            Some(_) | None => {}
        }
    }
    recent.finish()
}

fn assistant_content(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => non_empty(text),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            non_empty(&text)
        }
        _ => None,
    }
}

/// Codex emits clean user and assistant text as `event_msg` records. Tool
/// results live in `response_item` records; injected user/developer messages,
/// reasoning, and tool-call requests are excluded.
fn codex_entries(lines: impl Iterator<Item = String>) -> Vec<TranscriptEntry> {
    codex_entries_into(lines, RecentEntries::default())
}

fn codex_entries_into(
    lines: impl Iterator<Item = String>,
    mut recent: RecentEntries,
) -> Vec<TranscriptEntry> {
    // Codex has used two different user-turn records. Keep their bounded
    // windows separate, then prefer the complete response-item stream when
    // present so duplicate event records cannot evict genuine user turns.
    let mut event_users = KindEntries::with_caps(recent.user.earliest_cap, recent.user.recent_cap);
    let mut response_users =
        KindEntries::with_caps(recent.user.earliest_cap, recent.user.recent_cap);
    let mut has_response_user = false;
    for entry in lines.filter_map(|line| serde_json::from_str::<Value>(&line).ok()) {
        match entry.get("type").and_then(Value::as_str) {
            Some("event_msg") => {
                let Some(payload) = entry.get("payload") else {
                    continue;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("user_message") => {
                        if let Some(message) = genuine_request_text(&AgentClass::Codex, &entry) {
                            push_codex_user(&mut recent, &mut event_users, &message);
                        }
                    }
                    Some("agent_message") => {
                        if let Some(message) = payload.get("message").and_then(Value::as_str) {
                            recent.push(TranscriptEntryKind::Assistant, message.to_string());
                        }
                    }
                    Some(_) | None => {}
                }
            }
            Some("response_item") => {
                let Some(payload) = entry.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                {
                    if let Some(message) = genuine_request_text(&AgentClass::Codex, &entry) {
                        push_codex_user(&mut recent, &mut response_users, &message);
                        has_response_user = true;
                    }
                    continue;
                }
                if !matches!(
                    payload.get("type").and_then(Value::as_str),
                    Some("custom_tool_call_output" | "function_call_output")
                ) {
                    continue;
                }
                if let Some(output) = textual_value(payload.get("output")) {
                    recent.push(TranscriptEntryKind::Tool, output);
                }
            }
            Some(_) | None => {}
        }
    }
    recent.user = if has_response_user {
        response_users
    } else {
        event_users
    };
    recent.finish()
}

fn push_codex_user(recent: &mut RecentEntries, queue: &mut KindEntries, content: &str) {
    let content = content.trim();
    if content.is_empty() {
        return;
    }
    queue.push(
        recent.next_sequence,
        TranscriptEntry {
            kind: TranscriptEntryKind::User,
            content: content.to_string(),
        },
    );
    recent.next_sequence = recent.next_sequence.wrapping_add(1);
}

pub(crate) fn is_codex_context_envelope(message: &str) -> bool {
    is_codex_injected_message(message)
}

/// Extracts text from the string/array/block shapes used by Claude and Codex
/// tool results. Image/base64 blocks have no textual field and are omitted.
pub(crate) fn textual_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => non_empty(text),
        Value::Array(items) => {
            // Recurse per item instead of re-deriving only the object-shaped
            // extraction here: a bare scalar item (raw string/number/bool)
            // must go through the same rules as every other shape, not be
            // silently dropped because it isn't wrapped in an object.
            let text = items
                .iter()
                .filter_map(|item| textual_value(Some(item)))
                .collect::<Vec<_>>()
                .join("\n");
            non_empty(&text)
        }
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .and_then(non_empty)
            .or_else(|| textual_value(object.get("content"))),
        Value::Null => None,
    }
}

fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Antigravity's conversation database is binary. Its adjacent history JSONL
/// currently exposes user-entered display text only; terminal-screen context
/// still supplies the latest visible agent answer to the retitle prompt.
fn antigravity_recent_entries(transcript_path: &Path) -> anyhow::Result<Vec<TranscriptEntry>> {
    let Some(session_id) = transcript_path.file_stem().and_then(|value| value.to_str()) else {
        return Ok(Vec::new());
    };
    let Some(antigravity_dir) = transcript_path.parent().and_then(Path::parent) else {
        return Ok(Vec::new());
    };
    // `history.jsonl` is an inferred sibling, not a path the caller already
    // verified (unlike `transcript_path` itself). A session whose history
    // file has not been written yet is "no context available", the same as
    // the two soft exits above -- not a hard failure worth aborting the
    // retitle attempt over.
    let file = match std::fs::File::open(antigravity_dir.join("history.jsonl")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    #[allow(clippy::lines_filter_map_ok)]
    let lines = BufReader::new(file).lines().filter_map(Result::ok);
    let mut recent = RecentEntries::default();
    for entry in lines.filter_map(|line| serde_json::from_str::<Value>(&line).ok()) {
        if entry.get("conversationId").and_then(Value::as_str) != Some(session_id) {
            continue;
        }
        if let Some(display) = genuine_request_text(&AgentClass::Antigravity, &entry) {
            recent.push(TranscriptEntryKind::User, display);
        }
    }
    Ok(recent.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(text: &str) -> impl Iterator<Item = String> + '_ {
        text.lines().map(str::to_string)
    }

    #[test]
    fn user_prompt_history_shows_goal_as_typed_and_has_no_gap_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut lines = vec![
            r#"{"type":"user","message":{"content":"<command-name>/goal</command-name>\n<command-message>goal</command-message>\n<command-args>ship it</command-args>"}}"#.to_string(),
        ];
        for index in 0..25 {
            lines.push(format!(
                r#"{{"type":"user","message":{{"content":"prompt {index}"}}}}"#
            ));
        }
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let all = user_prompt_history(&AgentClass::Claude, &path, 50).unwrap();
        assert_eq!(all[0], "/goal ship it");
        assert_eq!(all.len(), 26);

        let newest = user_prompt_history(&AgentClass::Claude, &path, 5).unwrap();
        assert_eq!(newest.len(), 5);
        assert_eq!(newest[4], "prompt 24");
        assert!(newest.iter().all(|prompt| prompt.starts_with("prompt ")));
    }

    #[test]
    fn read_user_prompts_tails_appended_lines_and_skips_a_partial_one() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n",
        )
        .unwrap();

        let first = read_user_prompts(&AgentClass::Claude, &path, 0, 50).unwrap();
        assert_eq!(first.prompts, vec!["one"]);
        assert!(first.replace);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(
            b"{\"type\":\"user\",\"message\":{\"content\":\"two\"}}\n{\"type\":\"user\",\"mess",
        )
        .unwrap();
        let second = read_user_prompts(&AgentClass::Claude, &path, first.next_offset, 50).unwrap();
        assert_eq!(second.prompts, vec!["two"]);
        assert!(!second.replace);

        file.write_all(b"age\":{\"content\":\"three\"}}\n").unwrap();
        let third = read_user_prompts(&AgentClass::Claude, &path, second.next_offset, 50).unwrap();
        assert_eq!(third.prompts, vec!["three"]);

        std::fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"content\":\"fresh\"}}\n",
        )
        .unwrap();
        let truncated =
            read_user_prompts(&AgentClass::Claude, &path, third.next_offset, 50).unwrap();
        assert_eq!(truncated.prompts, vec!["fresh"]);
        assert!(truncated.replace);
    }

    #[test]
    fn claude_extracts_user_assistant_and_tool_entries_in_order() {
        let contents = [
            r#"{"type":"user","isSidechain":false,"message":{"content":"fix login"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"private"},{"type":"text","text":"I found the auth handler."},{"type":"tool_use","name":"Read"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"handler source"}]}}"#,
            r#"{"type":"user","isSidechain":true,"message":{"content":"subagent prompt"}}"#,
        ]
        .join("\n");

        assert_eq!(
            claude_entries(lines_of(&contents)),
            vec![
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "fix login".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::Assistant,
                    content: "I found the auth handler.".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::Tool,
                    content: "handler source".to_string(),
                },
            ]
        );
    }

    #[test]
    fn codex_extracts_clean_messages_and_textual_tool_outputs() {
        let contents = [
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>ignore</environment_context>"}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"write tests"}}"#,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"The failing path is isolated."}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","output":[{"type":"input_text","text":"test output"},{"type":"input_text","text":"second block"}]}}"#,
        ]
        .join("\n");

        assert_eq!(
            codex_entries(lines_of(&contents)),
            vec![
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "write tests".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::Assistant,
                    content: "The failing path is isolated.".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::Tool,
                    content: "test output\nsecond block".to_string(),
                },
            ]
        );
    }

    #[test]
    fn codex_event_notifications_do_not_establish_a_user_task() {
        let lines = [
            serde_json::json!({"type":"event_msg", "payload":{"type":"user_message", "message":"Ilium progress monitor 42 reports completion"}}).to_string(),
            serde_json::json!({"type":"event_msg", "payload":{"type":"user_message", "message":"<environment_context>startup</environment_context>"}}).to_string(),
        ];
        assert!(codex_entries(lines.into_iter()).is_empty());
    }

    #[test]
    fn codex_response_item_user_turns_supersede_sparse_goal_events() {
        let contents = [
            r#"{"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"old advisor setup"}}}"#,
            r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /project\n<INSTRUCTIONS>policy</INSTRUCTIONS>"}]}}"##,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"extension boards"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<codex_internal_context source=\"goal\">continuation</codex_internal_context>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add board folders"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Ilium progress monitor 42 reports completion"}]}}"#,
        ]
        .join("\n");
        assert_eq!(
            codex_entries(lines_of(&contents)),
            vec![
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "extension boards".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "add board folders".to_string(),
                }
            ]
        );
    }

    #[test]
    fn each_entry_kind_keeps_its_own_recent_window() {
        let mut lines = Vec::new();
        for index in 0..(RECENT_ENTRY_COUNT_PER_KIND + 2) {
            lines.push(format!(
                r#"{{"type":"event_msg","payload":{{"type":"user_message","message":"user {index}"}}}}"#
            ));
            lines.push(format!(
                r#"{{"type":"event_msg","payload":{{"type":"agent_message","message":"assistant {index}"}}}}"#
            ));
            lines.push(format!(
                r#"{{"type":"response_item","payload":{{"type":"function_call_output","output":"tool {index}"}}}}"#
            ));
        }

        let entries = codex_entries(lines.into_iter());
        // Every pushed entry after the pinned earliest ones fits inside the
        // recent window here (RECENT_ENTRY_COUNT_PER_KIND + 2 pushed, minus
        // EARLIEST_ENTRY_COUNT_PER_KIND pinned, is still <=
        // RECENT_ENTRY_COUNT_PER_KIND), so nothing is evicted at all --
        // eviction is covered by `earliest_entries_survive_being_evicted_from_the_recent_window`
        // below instead.
        assert_eq!(entries.len(), (RECENT_ENTRY_COUNT_PER_KIND + 2) * 3);
        assert!(entries.iter().any(|entry| entry.content == "user 0"));
        assert!(entries.iter().any(|entry| entry.content == "user 2"));
        assert!(entries.iter().any(|entry| entry.content == "assistant 2"));
        assert!(entries.iter().any(|entry| entry.content == "tool 2"));
    }

    #[test]
    fn earliest_entries_survive_being_evicted_from_the_recent_window() {
        let total = EARLIEST_ENTRY_COUNT_PER_KIND + RECENT_ENTRY_COUNT_PER_KIND + 2;
        let mut lines = Vec::new();
        for index in 0..total {
            lines.push(format!(
                r#"{{"type":"event_msg","payload":{{"type":"user_message","message":"user {index}"}}}}"#
            ));
        }

        let entries = codex_entries(lines.into_iter());
        // The earliest EARLIEST_ENTRY_COUNT_PER_KIND are pinned and always
        // survive, even though enough later entries pushed the rolling
        // recent window past its cap to evict the entries right after them.
        for index in 0..EARLIEST_ENTRY_COUNT_PER_KIND {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.content == format!("user {index}")),
                "earliest entry {index} should have been pinned"
            );
        }
        assert!(!entries
            .iter()
            .any(|entry| entry.content == format!("user {EARLIEST_ENTRY_COUNT_PER_KIND}")));
        assert!(entries
            .iter()
            .any(|entry| entry.content == format!("user {}", total - 1)));
        // Chronological order survives the earliest/recent split: the merge
        // sorts by the same global sequence every push used. The synthetic
        // gap marker doesn't match "user <index>" so it's excluded here and
        // checked separately below.
        let positions: Vec<usize> = entries
            .iter()
            .filter(|entry| entry.content.starts_with("user "))
            .map(|entry| {
                entry.content["user ".len()..]
                    .parse::<usize>()
                    .expect("content is \"user <index>\"")
            })
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        // total pushes total = EARLIEST_ENTRY_COUNT_PER_KIND + RECENT_ENTRY_COUNT_PER_KIND + 2;
        // 3 are pinned as earliest, so RECENT_ENTRY_COUNT_PER_KIND + 2 - 0 = 17 flow
        // through `recent` against its cap of RECENT_ENTRY_COUNT_PER_KIND (15), evicting 2.
        let expected_dropped = total - EARLIEST_ENTRY_COUNT_PER_KIND - RECENT_ENTRY_COUNT_PER_KIND;
        assert!(
            entries.iter().any(|entry| entry.content
                == format!("[{expected_dropped} earlier user entries omitted]")),
            "expected a gap marker naming exactly the {expected_dropped} evicted entries"
        );
    }

    #[test]
    fn no_gap_marker_appears_when_nothing_was_evicted() {
        let mut lines = Vec::new();
        for index in 0..(RECENT_ENTRY_COUNT_PER_KIND + 2) {
            lines.push(format!(
                r#"{{"type":"event_msg","payload":{{"type":"user_message","message":"user {index}"}}}}"#
            ));
        }
        let entries = codex_entries(lines.into_iter());
        assert!(!entries
            .iter()
            .any(|entry| entry.content.contains("omitted")));
    }

    #[test]
    fn malformed_lines_are_skipped_without_hiding_later_entries() {
        let entries = claude_entries(lines_of(
            "not-json\n{\"type\":\"user\",\"message\":{\"content\":\"still read\"}}",
        ));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "still read");
    }

    #[test]
    fn textual_value_falls_back_to_content_when_text_is_blank() {
        let item = serde_json::json!([{"text": "   ", "content": "real text"}]);
        assert_eq!(textual_value(Some(&item)), Some("real text".to_string()));
    }

    #[test]
    fn textual_value_keeps_bare_scalar_items_inside_an_array() {
        let item = serde_json::json!(["raw string", 42, true]);
        assert_eq!(
            textual_value(Some(&item)),
            Some("raw string\n42\ntrue".to_string())
        );
    }

    #[test]
    fn other_agent_class_never_touches_the_filesystem() {
        let missing = Path::new("/nonexistent/ilium-transcript-context/session.jsonl");
        assert!(
            recent_transcript_entries(&AgentClass::Other("custom".to_string()), missing)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn antigravity_reads_matching_user_history() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("antigravity-cli");
        let conversations = root.join("conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        let session_id = "3a333333-3333-4333-8333-333333333333";
        let conversation_path = conversations.join(format!("{session_id}.db"));
        std::fs::write(&conversation_path, "fixture").unwrap();
        std::fs::write(
            root.join("history.jsonl"),
            [
                serde_json::json!({"conversationId": "other", "display": "ignore"}),
                serde_json::json!({"conversationId": session_id, "display": "first task"}),
                serde_json::json!({"conversationId": session_id, "display": "second task"}),
            ]
            .into_iter()
            .map(|entry| entry.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();

        assert_eq!(
            recent_transcript_entries(&AgentClass::Antigravity, &conversation_path).unwrap(),
            vec![
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "first task".to_string(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::User,
                    content: "second task".to_string(),
                },
            ]
        );
    }

    #[test]
    fn antigravity_missing_history_file_returns_empty_instead_of_erroring() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("antigravity-cli");
        let conversations = root.join("conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        let session_id = "4b444444-4444-4444-8444-444444444444";
        let conversation_path = conversations.join(format!("{session_id}.db"));
        std::fs::write(&conversation_path, "fixture").unwrap();
        // No history.jsonl written at all -- the session simply has no
        // recorded history yet, distinct from a real I/O failure.

        assert_eq!(
            recent_transcript_entries(&AgentClass::Antigravity, &conversation_path).unwrap(),
            Vec::new()
        );
    }

    // ---- Codex incremental, backward and gated reads ----

    fn codex_user_pair(index: usize) -> [String; 2] {
        // Codex records each user turn twice: a clean event and a response item.
        [
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"user_message","message":"prompt {index}"}}}}"#
            ),
            format!(
                r#"{{"type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"prompt {index}"}}]}}}}"#
            ),
        ]
    }

    fn codex_noise(index: usize) -> [String; 3] {
        [
            format!(
                r#"{{"type":"response_item","payload":{{"type":"function_call_output","output":"say \"user\" {index}"}}}}"#
            ),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/x</cwd>\n</environment_context>"}]}}"#.to_string(),
            format!(r#"{{"type":"event_msg","payload":{{"type":"agent_message","message":"answer {index}"}}}}"#),
        ]
    }

    fn codex_lines(range: std::ops::Range<usize>, with_response: bool) -> String {
        let mut text = String::new();
        for index in range {
            let pair = codex_user_pair(index);
            text.push_str(&pair[0]);
            text.push('\n');
            if with_response {
                text.push_str(&pair[1]);
                text.push('\n');
            }
            for line in codex_noise(index) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        text
    }

    fn oracle(path: &Path, cap: usize) -> Vec<String> {
        read_user_prompts_forward(&AgentClass::Codex, path, 0, cap, false)
            .unwrap()
            .prompts
    }

    #[test]
    fn codex_backward_scan_equals_full_forward_read_across_block_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        for (with_response, count, cap) in
            [(true, 40, 7), (true, 3, 7), (false, 40, 7), (true, 40, 100)]
        {
            let mut text = codex_lines(0..count, with_response);
            text.push_str(
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"half written"#,
            );
            std::fs::write(&path, &text).unwrap();
            let expected = oracle(&path, cap);
            for block in [1u64, 7, 64, 211, 4096, 1 << 20] {
                let mut file = std::fs::File::open(&path).unwrap();
                let mut bytes = 0;
                let state =
                    codex_state_from_end(&mut file, text.len() as u64, cap, block, &mut bytes)
                        .unwrap();
                assert_eq!(state.prompts(), expected, "block {block} cap {cap}");
                let full =
                    read_user_prompts_forward(&AgentClass::Codex, &path, 0, cap, false).unwrap();
                assert_eq!(state.offset, full.next_offset, "block {block}");
            }
        }
    }

    #[test]
    fn codex_backward_scan_stops_early_but_keeps_exact_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        std::fs::write(&path, codex_lines(0..2000, true)).unwrap();
        let length = std::fs::metadata(&path).unwrap().len();
        let mut file = std::fs::File::open(&path).unwrap();
        let mut bytes = 0;
        let state = codex_state_from_end(&mut file, length, 5, 4096, &mut bytes).unwrap();
        assert_eq!(state.prompts(), oracle(&path, 5));
        assert!(bytes < length / 20, "read {bytes} of {length}");
    }

    #[test]
    fn codex_cursor_reads_are_gated_incremental_and_equal_to_a_full_read() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        std::fs::write(&path, codex_lines(0..30, true)).unwrap();
        let mut cursor = PromptCursor::default();
        let cap = 10;
        let first =
            read_user_prompts_with_cursor(&AgentClass::Codex, &path, 0, cap, &mut cursor).unwrap();
        assert!(first.replace);
        assert_eq!(first.prompts, oracle(&path, cap));
        let after_first = cursor.bytes_read;

        // Unchanged: no bytes read, nothing to apply.
        let gated = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            first.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert!(!gated.replace && gated.prompts.is_empty());
        assert_eq!(gated.next_offset, first.next_offset);
        assert_eq!(cursor.bytes_read, after_first);

        // Appended complete lines plus a partial one: only the new bytes are read.
        let appended = codex_lines(30..33, true);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(appended.as_bytes()).unwrap();
        file.write_all(br#"{"type":"event_msg","payl"#).unwrap();
        drop(file);
        let second = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            first.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert!(second.replace);
        assert_eq!(second.prompts, oracle(&path, cap));
        assert!(cursor.bytes_read - after_first < appended.len() as u64 + 64);

        // The partial line completes (this is a non-user record): the history
        // is unchanged, so the read reports nothing to apply.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"oad\":{\"type\":\"other\"}}\n").unwrap();
        drop(file);
        let third = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            second.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert!(!third.replace && third.prompts.is_empty());
        assert_eq!(third.next_offset, std::fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn codex_cursor_restarts_on_truncation_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let cap = 6;
        std::fs::write(&path, codex_lines(0..20, true)).unwrap();
        let mut cursor = PromptCursor::default();
        let first =
            read_user_prompts_with_cursor(&AgentClass::Codex, &path, 0, cap, &mut cursor).unwrap();

        // Truncated in place and rewritten shorter.
        std::fs::write(&path, codex_lines(100..103, true)).unwrap();
        let second = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            first.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert!(second.replace);
        assert_eq!(second.prompts, oracle(&path, cap));

        // Replaced by a different, longer file (new inode).
        let replacement = dir.path().join("replacement.jsonl");
        std::fs::write(&replacement, codex_lines(200..260, true)).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let third = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            second.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert!(third.replace);
        assert_eq!(third.prompts, oracle(&path, cap));
    }

    #[test]
    fn codex_event_only_history_switches_to_the_response_stream_when_it_appears() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        std::fs::write(&path, codex_lines(0..12, false)).unwrap();
        let mut cursor = PromptCursor::default();
        let cap = 4;
        let first =
            read_user_prompts_with_cursor(&AgentClass::Codex, &path, 0, cap, &mut cursor).unwrap();
        assert_eq!(first.prompts, oracle(&path, cap));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(codex_lines(12..13, true).as_bytes())
            .unwrap();
        drop(file);
        let second = read_user_prompts_with_cursor(
            &AgentClass::Codex,
            &path,
            first.next_offset,
            cap,
            &mut cursor,
        )
        .unwrap();
        assert_eq!(second.prompts, oracle(&path, cap));
        assert_eq!(second.prompts, vec!["prompt 12"]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn watched_cursor_skips_unchanged_transcripts_without_a_stat() {
        use ilium_platform::file_watch::{FileWatchConfig, FileWatcher};
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let line = |text: &str| format!(r#"{{"type":"user","message":{{"content":"{text}"}}}}"#);
        std::fs::write(&path, format!("{}\n", line("a"))).unwrap();
        let watcher = FileWatcher::start(FileWatchConfig {
            coalesce: std::time::Duration::from_millis(5),
            ..FileWatchConfig::default()
        })
        .unwrap();
        let changes = watcher.handle().subscribe();
        let mut cursor = PromptCursor {
            watch_override: Some(watcher.handle()),
            ..PromptCursor::default()
        };
        let first =
            read_user_prompts_with_cursor(&AgentClass::Claude, &path, 0, 50, &mut cursor).unwrap();
        assert_eq!(first.prompts, vec!["a"]);
        assert!(cursor.unchanged_by_watch(&AgentClass::Claude, &path, first.next_offset, 50));
        // Another transcript path, or a different resume offset, is not vouched for.
        assert!(!cursor.unchanged_by_watch(
            &AgentClass::Claude,
            &dir.path().join("other.jsonl"),
            first.next_offset,
            50
        ));
        assert!(!cursor.unchanged_by_watch(&AgentClass::Claude, &path, 0, 50));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{}", line("b")).unwrap();
        drop(file);
        changes
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(!cursor.unchanged_by_watch(&AgentClass::Claude, &path, first.next_offset, 50));
        let tail = read_user_prompts_with_cursor(
            &AgentClass::Claude,
            &path,
            first.next_offset,
            50,
            &mut cursor,
        )
        .unwrap();
        assert_eq!(tail.prompts, vec!["b"]);
        assert!(cursor.unchanged_by_watch(&AgentClass::Claude, &path, tail.next_offset, 50));
    }

    #[test]
    fn claude_cursor_gates_unchanged_files_and_restarts_on_replacement() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let line = |text: &str| format!(r#"{{"type":"user","message":{{"content":"{text}"}}}}"#);
        std::fs::write(&path, format!("{}\n{}\n", line("a"), line("b"))).unwrap();
        let mut cursor = PromptCursor::default();
        let first =
            read_user_prompts_with_cursor(&AgentClass::Claude, &path, 0, 50, &mut cursor).unwrap();
        assert_eq!(first.prompts, vec!["a", "b"]);
        let read_so_far = cursor.bytes_read;
        let gated = read_user_prompts_with_cursor(
            &AgentClass::Claude,
            &path,
            first.next_offset,
            50,
            &mut cursor,
        )
        .unwrap();
        assert!(gated.prompts.is_empty() && !gated.replace);
        assert_eq!(cursor.bytes_read, read_so_far);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{}", line("c")).unwrap();
        drop(file);
        let tail = read_user_prompts_with_cursor(
            &AgentClass::Claude,
            &path,
            first.next_offset,
            50,
            &mut cursor,
        )
        .unwrap();
        assert!(!tail.replace);
        assert_eq!(tail.prompts, vec!["c"]);

        // A different, longer file at the same path is read from the start.
        let replacement = dir.path().join("new.jsonl");
        let text: String = (0..20)
            .map(|index| line(&format!("n{index}")) + "\n")
            .collect();
        std::fs::write(&replacement, text).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let replaced = read_user_prompts_with_cursor(
            &AgentClass::Claude,
            &path,
            tail.next_offset,
            50,
            &mut cursor,
        )
        .unwrap();
        assert!(replaced.replace);
        assert_eq!(replaced.prompts.len(), 20);
        assert_eq!(replaced.prompts[0], "n0");
    }

    /// Run with `--ignored --nocapture`: bytes read per tick for a large
    /// synthetic Codex rollout, before (full forward read) and after.
    #[test]
    #[ignore = "measurement"]
    fn measure_codex_bytes_read_per_tick() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        let filler = "x".repeat(4000);
        for index in 0..40_000 {
            if index % 100 == 0 {
                for line in codex_user_pair(index / 100) {
                    writeln!(file, "{line}").unwrap();
                }
            }
            writeln!(
                file,
                r#"{{"type":"response_item","payload":{{"type":"function_call_output","output":"{filler}"}}}}"#
            )
            .unwrap();
        }
        drop(file);
        let length = std::fs::metadata(&path).unwrap().len();
        let ticks = 20;
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            read_user_prompts_forward(&AgentClass::Codex, &path, 0, 100, false).unwrap();
        }
        let before = started.elapsed();
        let mut cursor = PromptCursor::default();
        let started = std::time::Instant::now();
        let mut offset = 0;
        for _ in 0..ticks {
            offset =
                read_user_prompts_with_cursor(&AgentClass::Codex, &path, offset, 100, &mut cursor)
                    .unwrap()
                    .next_offset;
        }
        let after = started.elapsed();
        println!(
            "file {length} bytes, {ticks} ticks: before {} bytes read ({before:?}); after {} bytes read ({after:?})",
            length * ticks,
            cursor.bytes_read
        );
    }
}
