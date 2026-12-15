//! Agent detection: two independent, pure signals about a terminal pane.
//!
//! `identify_agent` walks an already-populated `sysinfo::System` process
//! tree to answer "which agent CLI (if any) is running below this pane's
//! shell" -- the *identity* signal, driven by the first-party
//! `BuiltinAgentProvider::ALL` table plus this crate's own
//! [`GENERIC_AGENT_SIGNATURES`] registry. `classify_activity` scans the
//! pane's rendered
//! plain-text screen contents to answer "is that agent working, blocked on
//! a confirmation, or idle" -- the *activity* signal.
//!
//! Both functions are pure: `classify_activity` takes only a `&str`, and
//! `identify_agent` takes a `&System` the caller has already refreshed
//! (via [`refresh`]) plus a process list it has already scanned. Neither
//! function owns a polling loop, a PTY, or any filesystem/`/proc` access
//! of its own -- that I/O (adaptive-interval scheduling, and the
//! I/O-heavy session-ID discovery that reads `/proc/<pid>/fd` and scans
//! transcript files) belongs to the caller (`ilium-server`'s detection
//! loop, currently `ilium`'s `app.rs` during the strangler-fig
//! migration), not to this crate.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use ilium_core::{
    AgentClass, AgentProcessKey, AgentProvider, AgentTurn, BuiltinAgentProvider, GoalState,
};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use unicode_width::UnicodeWidthChar;

/// Ensures process detection never consumes the host's file-descriptor budget.
///
/// `sysinfo` otherwise keeps one `/proc/<pid>/stat` descriptor open for up to
/// half the process limit. A long-lived ilium server only refreshes processes
/// occasionally, so retaining thousands of descriptors between ticks costs
/// substantially more than reopening the handful of files it needs.
pub fn configure_process_refresh() {
    #[cfg(target_os = "linux")]
    {
        let _ = sysinfo::set_open_files_limit(0);
    }
}

/// One entry in the agent-identity registry: a lowercase substring to
/// match against a process name, and how to build the resulting
/// [`AgentClass`] from the matched (lowercased) name.
///
/// New agent CLI support is a new entry here, not a new branch in an
/// if/else chain -- see `CLAUDE.md`'s layering rule. `pub` (and its fields
/// `pub`) so a caller can also build its own signatures at runtime -- see
/// [`identify_agent_with_extra`] -- from user config
/// (`ilium-server/src/config.rs`'s `[[detection.custom_signatures]]`)
/// rather than that config surface needing a parallel matching code path.
///
/// `name_substring` is `Cow<'static, str>` rather than plain `&'static
/// str` so the same type serves both the compile-time [`GENERIC_AGENT_SIGNATURES`]
/// table (`Cow::Borrowed`) and signatures built at runtime from an owned
/// `String` read out of a config file (`Cow::Owned`), with no separate
/// "config signature" type needed. `class_of` stays a plain `fn` pointer
/// (not a boxed closure) since every signature -- built-in or
/// config-provided -- only ever needs one of three fixed shapes (always
/// `Claude`, always `Codex`, or `Other` carrying whatever process name
/// actually matched); a non-capturing closure literal coerces to `fn`
/// automatically, so config-provided signatures build these the same way
/// the built-in ones do, no dynamic dispatch required.
///
/// Deliberately does not derive `PartialEq`/`Eq`: `class_of` is a `fn`
/// pointer, and comparing those is documented as unreliable (their
/// addresses aren't guaranteed stable across codegen units) -- nothing in
/// this crate or its callers needs to compare two signatures for equality,
/// so there's no reason to take on that footgun.
#[derive(Debug, Clone)]
pub struct AgentSignature {
    /// Lowercase substring matched against a process's name.
    pub name_substring: Cow<'static, str>,
    /// Builds the `AgentClass` for a match. Receives the matched
    /// (lowercased) process name so `AgentClass::Other` can carry the
    /// exact name that matched.
    pub class_of: fn(matched_name: &str) -> AgentClass,
}

/// Built-in generic signatures that do not expose a launch/resume/session
/// contract. First-party providers live in `BuiltinAgentProvider::ALL`, so a
/// new supported CLI is registered exactly once in `ilium-core` rather than
/// being copied into detection, launch, and persistence tables.
const GENERIC_AGENT_SIGNATURES: &[AgentSignature] = &[
    AgentSignature {
        name_substring: Cow::Borrowed("opencode"),
        class_of: |matched_name| AgentClass::Other(matched_name.to_string()),
    },
    AgentSignature {
        name_substring: Cow::Borrowed("aider"),
        class_of: |matched_name| AgentClass::Other(matched_name.to_string()),
    },
];

/// The agent CLI identity found below a pane's shell, and the OS pid of
/// the matched process. Session/thread-ID discovery is deliberately not
/// part of this type -- that's I/O-heavy app-level orchestration (reading
/// `/proc/<pid>/fd`, scanning transcript files) that lives one layer up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity {
    pub class: AgentClass,
    pub pid: u32,
    /// Process generation. A reused PID must not inherit a prior goal.
    pub started_at_unix_seconds: u64,
    /// Exact executable/process name that matched the registry, retained so
    /// diagnostics can explain the identity decision without re-reading the
    /// live process table later.
    pub process_name: String,
    /// Registry substring that matched `process_name`.
    pub matched_signature: String,
    /// Number of process-tree edges between the pane shell and the matched
    /// agent process (`0` when the directly spawned child is the agent).
    pub process_tree_depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityEvidence {
    InterruptMarker,
    GenericLiveStatus,
    ClaudeLiveStatus,
    CodexLiveStatus,
    BackgroundWait,
    BackgroundTaskWait,
    ConfirmationPrompt,
    SelectionPrompt,
    FolderTrustPrompt,
    NoActiveMarker,
}

impl ActivityEvidence {
    /// Names the predicate that actually selected this activity. These are
    /// structural and substring rules, not regular expressions.
    pub const fn description(self) -> &'static str {
        match self {
            Self::InterruptMarker => "screen line contains the exact marker esc to interrupt",
            Self::GenericLiveStatus => {
                "generic live status line contains an ellipsis and elapsed-time token"
            }
            Self::ClaudeLiveStatus => {
                "Claude live status line contains an ellipsis and elapsed-time token"
            }
            Self::CodexLiveStatus => {
                "Codex present-tense working status line contains an elapsed-time token"
            }
            Self::BackgroundWait => "newest eligible status line starts with waiting for and contains background and agent or task",
            Self::BackgroundTaskWait => {
                "completed-turn summary line contains a numbered still running suffix"
            }
            Self::ConfirmationPrompt => "visible confirmation prompt has a yes/no choice",
            Self::SelectionPrompt => {
                "visible interactive menu has selection or select/cancel chrome"
            }
            Self::FolderTrustPrompt => "Claude folder trust prompt is visible",
            Self::NoActiveMarker => {
                "none of the interrupt marker, provider live-status, background-wait, post-turn running-suffix, confirmation, Claude folder-trust, or selection predicates matched"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityClassification {
    pub turn: AgentTurn,
    pub evidence: ActivityEvidence,
    /// One bounded, control-character-free terminal-chrome line that produced
    /// the positive classification. `None` for the negative `NoActiveMarker`
    /// conclusion, which is explained by the checked marker families instead.
    pub matched_line: Option<String>,
}

/// Substring some agent CLIs render continuously while a turn is in
/// progress (older Claude Code builds, some Codex CLI versions). Kept as
/// one recognized trigger, but NOT the only one: a live probe against a
/// real, current Claude Code session (v2.1.207) showed its actual
/// in-progress line never contains this text at all -- it looks like
/// `"✢ Moonwalking… (running stop hooks… 1/2 · 6s · ↓ 4 tokens)"`. See
/// `looks_like_live_status_line` for the heuristic that actually catches
/// that format.
const WORKING_MARKER: &str = "esc to interrupt";

/// Scans a pane's plain-text screen contents (as returned by
/// `vt100::Screen::contents()`) for activity markers and classifies it.
///
/// A bottom-anchored question dialog wins over stale activity chrome.
/// Otherwise working signals precede background waits. A recognized Claude
/// completed-turn summary supersedes earlier activity rows while retaining
/// its own still-running suffix and every later row. Approval checks retain
/// the whole screen. Next, a background-wait line
/// (`looks_like_background_wait_line`) means the agent dispatched
/// subagents/background tasks and is actively blocked mid-turn waiting on
/// them, not streaming foreground output. Distinct from that,
/// `looks_like_background_task_wait_line` catches Claude Code's
/// completed-turn summary line (e.g. "Cogitated for 3m 11s") growing a
/// "· 1 shell still running" (or "monitor", or any other noun the CLI's
/// wording uses) suffix while something it started in the background is
/// still executing -- the turn itself already wrapped up, so this reads as
/// `BackgroundTaskStillRunning` rather than the actively-blocked
/// `WaitingBackground`; without this check that pane would misreport as
/// finished (and the server's `promote_to_done` would mark it `Done`) while
/// real work is still in flight. Absent both, either a y/n-style
/// confirmation box or a general multiple-choice/question prompt (see
/// `looks_like_confirmation_prompt` and `looks_like_selection_prompt`)
/// means the agent is blocked waiting on the user. Anything else is
/// `Idle`.
pub fn classify_activity(screen_text: &str) -> AgentTurn {
    classify_activity_detailed(screen_text).turn
}

pub fn classify_activity_detailed(screen_text: &str) -> ActivityClassification {
    classify_screen_activity(None, screen_text)
}

/// Classifies activity with the detected provider's status-line vocabulary.
///
/// Claude Code's current live status uses a whimsical verb, a Unicode ellipsis,
/// and an elapsed-time token. Codex also renders elapsed times in completed
/// transcript rows, so applying that shape to every provider turns finished
/// Codex panes back into `Working`. Provider-specific status recognition keeps
/// the shared activity contract while isolating each CLI's volatile UI text.
pub fn classify_activity_for_agent(class: &AgentClass, screen_text: &str) -> AgentTurn {
    classify_activity_for_agent_detailed(class, screen_text).turn
}

pub fn classify_activity_for_agent_detailed(
    class: &AgentClass,
    screen_text: &str,
) -> ActivityClassification {
    classify_screen_activity(Some(class), screen_text)
}

/// The single activity-precedence chain both public entry points run.
///
/// `class` is `None` when no agent CLI has been identified for the pane.
/// Everything except the live-status rule is provider-independent, so the
/// precedence order lives here once: duplicating the chain per entry point is
/// exactly how the generic and provider-aware paths would silently drift apart
/// when a new marker family is added to one of them.
fn classify_screen_activity(
    class: Option<&AgentClass>,
    screen_text: &str,
) -> ActivityClassification {
    let status_text = current_status_text(class, screen_text);
    let (turn, evidence) = if looks_like_bottom_anchored_question_dialog(screen_text) {
        // A modal question dialog blocks the turn no matter what stale status
        // chrome ("esc to interrupt", a spinner row) is still drawn above it.
        (
            AgentTurn::WaitingApproval,
            ActivityEvidence::SelectionPrompt,
        )
    } else if status_text.contains(WORKING_MARKER) {
        (AgentTurn::Working, ActivityEvidence::InterruptMarker)
    } else if let Some(live_status) = live_status_evidence(class, status_text) {
        (AgentTurn::Working, live_status)
    } else if looks_like_background_wait_line(status_text) {
        (
            AgentTurn::WaitingSubagents,
            ActivityEvidence::BackgroundWait,
        )
    } else if looks_like_background_task_wait_line(status_text) {
        (AgentTurn::Settling, ActivityEvidence::BackgroundTaskWait)
    } else if looks_like_confirmation_prompt(screen_text) {
        (
            AgentTurn::WaitingApproval,
            ActivityEvidence::ConfirmationPrompt,
        )
    } else if looks_like_claude_folder_trust_prompt(screen_text) {
        (
            AgentTurn::WaitingApproval,
            ActivityEvidence::FolderTrustPrompt,
        )
    } else if looks_like_selection_prompt(screen_text) {
        (
            AgentTurn::WaitingApproval,
            ActivityEvidence::SelectionPrompt,
        )
    } else {
        (AgentTurn::Idle, ActivityEvidence::NoActiveMarker)
    };
    let evidence_text = match evidence {
        ActivityEvidence::ConfirmationPrompt
        | ActivityEvidence::SelectionPrompt
        | ActivityEvidence::FolderTrustPrompt => screen_text,
        _ => status_text,
    };
    ActivityClassification {
        turn,
        evidence,
        matched_line: activity_evidence_line(evidence, evidence_text),
    }
}

/// Which "this agent is mid-turn" status-line rule applies, given what is
/// known about the provider rendering the screen.
///
/// The generic ellipsis-plus-elapsed-time shape is the right default when no
/// agent CLI has been identified, but it must never be applied to Codex: Codex
/// keeps completed timing summaries (which carry both an ellipsis and an
/// elapsed-time token) on screen, so the generic shape would turn every
/// finished Codex pane back into `Working`. Providers with no recognized live
/// status line fall through to the shared marker families instead of guessing.
fn live_status_evidence(class: Option<&AgentClass>, screen_text: &str) -> Option<ActivityEvidence> {
    match class {
        None => {
            looks_like_live_status_line(screen_text).then_some(ActivityEvidence::GenericLiveStatus)
        }
        Some(AgentClass::Claude) => (looks_like_live_status_line(screen_text)
            || claude_ascii_live_status_line(screen_text).is_some())
        .then_some(ActivityEvidence::ClaudeLiveStatus),
        Some(AgentClass::Codex) => looks_like_codex_live_status_line(screen_text)
            .then_some(ActivityEvidence::CodexLiveStatus),
        Some(AgentClass::Antigravity | AgentClass::Other(_)) => None,
    }
}

/// Recovers the exact short terminal-chrome line behind a positive evidence
/// code. This intentionally runs after the cheap classifier has selected one
/// rule, keeping the public evidence complete without making every predicate
/// allocate while it searches.
///
/// Every arm reuses the very predicate the classifier ran, so the reported
/// evidence line can never describe a different rule than the one that
/// actually fired -- re-stating a predicate inline here is how the two copies
/// drift apart.
fn activity_evidence_line(evidence: ActivityEvidence, screen_text: &str) -> Option<String> {
    if evidence == ActivityEvidence::ClaudeLiveStatus {
        if let Some(line) = claude_ascii_live_status_line(screen_text) {
            return Some(bounded_terminal_evidence(line));
        }
    }
    let line_matches_evidence: fn(&str) -> bool = match evidence {
        ActivityEvidence::InterruptMarker => is_interrupt_marker_line,
        ActivityEvidence::GenericLiveStatus | ActivityEvidence::ClaudeLiveStatus => {
            is_live_status_line
        }
        ActivityEvidence::CodexLiveStatus => is_codex_live_status_line,
        ActivityEvidence::BackgroundWait => is_background_wait_line,
        ActivityEvidence::BackgroundTaskWait => is_background_task_wait_line,
        ActivityEvidence::ConfirmationPrompt => is_confirmation_prompt_line,
        ActivityEvidence::SelectionPrompt => is_selection_prompt_line,
        ActivityEvidence::FolderTrustPrompt => is_claude_folder_trust_choice_line,
        ActivityEvidence::NoActiveMarker => return None,
    };
    let mut matching_lines = screen_text
        .lines()
        .filter(|line| line_matches_evidence(line));
    let matched_line = match evidence {
        ActivityEvidence::ConfirmationPrompt
        | ActivityEvidence::SelectionPrompt
        | ActivityEvidence::FolderTrustPrompt => matching_lines.next(),
        // Report the newest eligible activity row, matching the chronology rule.
        _ => matching_lines.next_back(),
    };
    matched_line.map(bounded_terminal_evidence)
}

/// Keeps durable diagnostic excerpts useful and safe for terminal rendering.
/// The excerpt is evidence, not a transcript dump.
fn bounded_terminal_evidence(line: &str) -> String {
    const MAXIMUM_EVIDENCE_CHARACTERS: usize = 240;

    let mut evidence = String::new();
    for character in line.trim().chars().take(MAXIMUM_EVIDENCE_CHARACTERS) {
        evidence.push(if character.is_control() {
            '\u{fffd}'
        } else {
            character
        });
    }
    if line.trim().chars().count() > MAXIMUM_EVIDENCE_CHARACTERS {
        evidence.push('…');
    }
    evidence
}

/// Returns whether a detected first-party agent is visibly at the start of
/// a fresh conversation. This is intentionally stricter than `Idle`: an
/// agent that has merely finished a turn also shows an empty composer, and
/// clearing that pane's useful title would be a false positive.
///
/// The universal cleared/new-conversation notice catches the explicit state
/// each provider renders immediately after `/clear`. Codex also has a stable
/// empty-composer screen with no transcript text, so it remains detectable
/// after that transient notice disappears. Unknown/custom agents fail closed.
pub fn is_fresh_agent_screen(class: &AgentClass, screen_text: &str) -> bool {
    let normalized = screen_text.to_ascii_lowercase();
    if [
        "conversation cleared",
        "conversation reset",
        "new conversation started",
        "started a new conversation",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
    {
        return matches!(
            class,
            AgentClass::Claude | AgentClass::Codex | AgentClass::Antigravity
        );
    }

    matches!(class, AgentClass::Codex)
        && normalized.contains("send a message")
        && screen_has_only_empty_composer_chrome(screen_text, "send a message")
}

/// Returns whether a detected agent visibly exposes its normal free-form
/// composer. This is deliberately a narrower contract than `Idle`: an agent
/// can be idle while still rendering an onboarding step, a permission choice,
/// or another modal that would consume an injected task as the wrong input.
///
/// The server uses this only for the one-shot initial prompt attached to a
/// newly-created agent pane. Unknown/custom agents fail closed because their
/// prompt chrome is not a stable contract ilium can safely infer.
///
/// The composer-visible check alone is not enough for any provider: some
/// providers (Codex confirmed) keep their composer hint rendered on screen
/// underneath an approval dialog or other modal, so a provider-specific
/// composer marker must still be combined with the shared activity gate --
/// otherwise a one-shot initial prompt gets injected into the modal instead
/// of the composer it was meant for.
///
/// This text-only entry point deliberately accepts only Codex composers whose
/// emptiness is unambiguous in plain text. Current Codex releases draw rotating
/// placeholder text after `›`; once terminal formatting is stripped, that is
/// indistinguishable from a user-authored draft. Callers with a live terminal
/// cursor and cell styling should use [`is_agent_prompt_ready_at_cursor`]
/// instead.
pub fn is_agent_prompt_ready(class: &AgentClass, screen_text: &str) -> bool {
    let normalized = screen_text.to_ascii_lowercase();
    let composer_visible = match class {
        AgentClass::Codex => screen_has_unambiguously_empty_codex_composer(screen_text),
        AgentClass::Claude => screen_has_claude_composer_cursor(screen_text),
        AgentClass::Antigravity => normalized.contains("type a message"),
        AgentClass::Other(_) => return false,
    };
    composer_visible
        && !matches!(
            classify_activity_for_agent(class, screen_text),
            AgentTurn::Working | AgentTurn::WaitingSubagents | AgentTurn::WaitingApproval
        )
}

/// Cursor-aware prompt readiness for callers that own a live terminal screen.
///
/// Codex renders rotating placeholder text in the same cells a typed draft
/// later occupies. Plain text therefore cannot distinguish `› Explain this
/// codebase` as a placeholder from the same words entered by a user. The
/// terminal cursor is one necessary signal: for an empty composer it remains
/// at the first input cell immediately after `› `, while ordinary typed input
/// advances it. It is not sufficient by itself because a user can move a dirty
/// draft back to the first cell. Codex renders placeholder text dim and
/// user-authored text normally, so every visible placeholder cell must also be
/// present in `dimmed_cells`. Antigravity exposes an empty composer as `>`;
/// its cursor must be immediately after that reserved prefix. Rows and columns
/// are zero-based, matching `vt100::Screen::cursor_position`. Claude and other
/// providers retain their text-only contracts.
pub fn is_agent_prompt_ready_at_cursor(
    class: &AgentClass,
    screen_text: &str,
    cursor_row: u16,
    cursor_column: u16,
    dimmed_cells: &[(u16, u16)],
) -> bool {
    if matches!(class, AgentClass::Antigravity) {
        let Some(composer_line) = screen_text.lines().nth(usize::from(cursor_row)) else {
            return false;
        };
        let leading_spaces = composer_line.len() - composer_line.trim_start_matches(' ').len();
        let expected_cursor_column = leading_spaces
            .checked_add(2)
            .and_then(|column| u16::try_from(column).ok());
        let composer_is_empty = composer_line[leading_spaces..].trim_end() == ">"
            && expected_cursor_column == Some(cursor_column)
            && !looks_like_selection_prompt(screen_text);
        return composer_is_empty
            && !matches!(
                classify_activity_for_agent(class, screen_text),
                AgentTurn::Working | AgentTurn::WaitingSubagents | AgentTurn::WaitingApproval
            );
    }
    if !matches!(class, AgentClass::Codex) {
        return is_agent_prompt_ready(class, screen_text);
    }

    let composer_visible = screen_has_unambiguously_empty_codex_composer(screen_text)
        || screen_has_empty_codex_composer_at_cursor(
            screen_text,
            cursor_row,
            cursor_column,
            dimmed_cells,
        );
    composer_visible
        && !matches!(
            classify_activity_for_agent(class, screen_text),
            AgentTurn::Working | AgentTurn::WaitingSubagents | AgentTurn::WaitingApproval
        )
}

/// One known one-time interstitial dialog a first-party agent CLI shows
/// outside its normal turn lifecycle -- distinct from
/// `classify_activity_for_agent`'s ongoing working/idle/approval states
/// because dialogs like this appear once, only at session (re)start, before
/// any turn exists to classify. A new known dialog is a new entry in
/// `INTERSTITIAL_PROMPTS`, not a new branch in an if/else chain -- same
/// registry shape as `GENERIC_AGENT_SIGNATURES`.
struct InterstitialPrompt {
    class: AgentClass,
    /// Every one of these substrings must appear in the bottom
    /// `INTERSTITIAL_PROMPT_ANCHOR_ROWS` rows of the screen for this prompt
    /// to match. Position, not phrasing alone, is what keeps this dialog's
    /// own wording -- which can legitimately appear elsewhere, e.g. quoted in
    /// an agent's transcript -- from producing a false positive.
    anchors: &'static [&'static str],
    /// The literal key sent to the pty to answer this prompt. No Enter
    /// follows -- Claude Code's numbered-choice prompts commit on the digit
    /// alone (verified live: pressing `2` with no Enter instantly resumed a
    /// full session).
    key_to_send: &'static str,
}

/// How many trailing screen rows are searched for interstitial-prompt
/// anchors. Wide enough to comfortably hold the whole dialog box (currently
/// 8 rows for the resume-session prompt) with margin for terminal-size
/// variance, narrow enough to exclude scrolled-off transcript text that
/// happens to quote the same wording.
const INTERSTITIAL_PROMPT_ANCHOR_ROWS: usize = 10;

const INTERSTITIAL_PROMPTS: &[InterstitialPrompt] = &[
    // Claude Code's "resume a large/old session" dialog, shown when resuming
    // a saved transcript that would consume a large share of usage limits.
    // Captured live via `claude --resume` on a 470k-token session
    // (2026-08-07); see `tests/fixtures/claude_code_resume_full_session_prompt.txt`.
    InterstitialPrompt {
        class: AgentClass::Claude,
        anchors: &[
            "Resume full session as-is",
            "Don't ask me again",
            "Enter to confirm",
        ],
        key_to_send: "2",
    },
];

/// Returns the key to send to answer a known one-time interstitial dialog
/// currently on screen for `class`, or `None` if no known dialog matches.
/// Callers own actually writing the key to the pty and any one-shot/latch
/// bookkeeping needed to send it at most once per dialog appearance -- this
/// function is a pure screen-text query with no memory of what it answered
/// last tick.
pub fn interstitial_prompt_response(class: &AgentClass, screen_text: &str) -> Option<&'static str> {
    let lines: Vec<&str> = screen_text.lines().collect();
    let tail_start = lines.len().saturating_sub(INTERSTITIAL_PROMPT_ANCHOR_ROWS);
    let tail = lines[tail_start..].join("\n");
    INTERSTITIAL_PROMPTS
        .iter()
        .find(|prompt| {
            prompt.class == *class && prompt.anchors.iter().all(|anchor| tail.contains(anchor))
        })
        .map(|prompt| prompt.key_to_send)
}

/// Recognizes Codex composer forms whose emptiness survives conversion to
/// plain text: a bare modern `›` prompt or the older empty bordered field.
fn screen_has_unambiguously_empty_codex_composer(screen_text: &str) -> bool {
    let lines: Vec<&str> = screen_text.lines().collect();
    lines.iter().enumerate().any(|(line_index, line)| {
        let trimmed = line.trim_start();
        if let Some(composer_content) = trimmed.strip_prefix('›') {
            return composer_content.trim().is_empty();
        }
        trimmed.eq_ignore_ascii_case("send a message")
            && codex_legacy_composer_box_is_empty(&lines[..line_index])
    })
}

/// Recognizes an empty modern Codex composer by requiring the live cursor to
/// remain at its first input cell. Placeholder wording is intentionally not
/// enumerated because Codex rotates it between releases.
fn screen_has_empty_codex_composer_at_cursor(
    screen_text: &str,
    cursor_row: u16,
    cursor_column: u16,
    dimmed_cells: &[(u16, u16)],
) -> bool {
    let Some(line) = screen_text.lines().nth(usize::from(cursor_row)) else {
        return false;
    };
    let leading_space_columns = line
        .chars()
        .take_while(|character| *character == ' ')
        .count();
    let Some(composer_content) = line
        .get(leading_space_columns..)
        .and_then(|trimmed| trimmed.strip_prefix('›'))
    else {
        return false;
    };
    if is_numbered_option_line(composer_content) {
        return false;
    }

    // `Screen::contents()` drops trailing blank cells. Accept either the cell
    // directly after `›` or the conventional first input cell after `› `.
    let first_column_after_marker = leading_space_columns.saturating_add(1);
    let first_input_column = first_column_after_marker.saturating_add(1);
    let cursor_is_at_first_input = usize::from(cursor_column) == first_column_after_marker
        || usize::from(cursor_column) == first_input_column;
    if !cursor_is_at_first_input {
        return false;
    }

    let mut column = first_column_after_marker;
    let mut saw_visible_placeholder_cell = false;
    for character in composer_content.chars() {
        let character_width = character.width().unwrap_or(0);
        if !character.is_whitespace() && character_width > 0 {
            saw_visible_placeholder_cell = true;
            let Ok(column) = u16::try_from(column) else {
                return false;
            };
            if !dimmed_cells.contains(&(cursor_row, column)) {
                return false;
            }
        }
        column = column.saturating_add(character_width);
    }

    saw_visible_placeholder_cell
}

fn codex_legacy_composer_box_is_empty(lines_before_label: &[&str]) -> bool {
    let mut preceding_lines = lines_before_label
        .iter()
        .rev()
        .map(|line| line.trim())
        .skip_while(|line| line.is_empty());
    let Some(bottom_border) = preceding_lines.next() else {
        return false;
    };
    if !is_codex_box_border(bottom_border, '╰', '╯') {
        return false;
    }

    let mut saw_empty_content_row = false;
    for line in preceding_lines {
        if is_codex_box_border(line, '╭', '╮') {
            return saw_empty_content_row;
        }
        if !is_empty_codex_box_row(line) {
            return false;
        }
        saw_empty_content_row = true;
    }
    false
}

fn is_codex_box_border(line: &str, left_corner: char, right_corner: char) -> bool {
    line.starts_with(left_corner)
        && line.ends_with(right_corner)
        && line.chars().all(|character| {
            matches!(character, '─' | ' ') || character == left_corner || character == right_corner
        })
}

fn is_empty_codex_box_row(line: &str) -> bool {
    line.starts_with('│')
        && line.ends_with('│')
        && line.chars().all(|character| matches!(character, '│' | ' '))
}

/// Claude's empty composer is a bordered terminal field whose content row is
/// just `>` (older builds) or `❯` (current builds). Requiring that isolated
/// row avoids confusing a prose quote or a numbered selector with a composer.
fn screen_has_claude_composer_cursor(screen_text: &str) -> bool {
    screen_text.lines().any(|line| {
        let content = line
            .trim()
            .trim_matches(|character| matches!(character, '│' | '|' | ' '))
            .trim();
        matches!(content, ">" | "❯")
    })
}

/// Ignores the box drawing around a known empty composer, then rejects any
/// remaining user/agent text. A completed Codex turn keeps transcript text
/// above its composer, so it cannot satisfy this deliberately narrow rule.
fn screen_has_only_empty_composer_chrome(screen_text: &str, composer_label: &str) -> bool {
    screen_text.lines().all(|line| {
        let trimmed = line.trim();
        trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case(composer_label)
            || trimmed
                .chars()
                .all(|character| matches!(character, '╭' | '╮' | '╰' | '╯' | '─' | '│' | ' '))
    })
}

/// Provider evidence about a persistent task goal in one visible-screen sample.
///
/// `Unknown` is deliberately distinct from `Inactive`: a provider can clear or
/// replace its footer while an approval dialog, help overlay, resize, or
/// multi-chunk redraw is in progress. The server retains an already-confirmed
/// goal for the same agent process across those inconclusive samples and clears
/// it only on explicit terminal evidence or process replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalEvidence {
    State(GoalState),
    Inactive,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalClassification {
    pub evidence: GoalEvidence,
    pub matched_line: Option<String>,
    /// Exact predicate family that selected the reported provider-owned line.
    /// `None` means the screen supplied no decisive goal evidence.
    pub matched_rule: Option<GoalEvidenceRule>,
    /// Literal marker tested inside the structurally selected provider row.
    /// This is `None` for negative or inconclusive evidence.
    pub matched_pattern: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalEvidenceRule {
    CodexFooterGoalSegment,
    CodexMetadataFooterWithoutGoal,
    ClaudeGoalIndicator,
    ClaudePausedNotice,
    ClaudeAchievedNotice,
    ClaudeFailedNotice,
    ClaudeClearedNotice,
    ClaudeIndicatorWithoutGoal,
}

impl GoalEvidenceRule {
    pub const fn description(self) -> &'static str {
        match self {
            Self::CodexFooterGoalSegment => "rightmost Codex goal segment in the status footer below its composer",
            Self::CodexMetadataFooterWithoutGoal => "Codex metadata footer below its composer contains no goal segment",
            Self::ClaudeGoalIndicator => "Claude /goal active indicator anchored to its composer",
            Self::ClaudePausedNotice => "newest current-turn Claude goal notice starts with Goal paused",
            Self::ClaudeAchievedNotice => "newest current-turn Claude goal notice starts with Goal achieved",
            Self::ClaudeFailedNotice => "newest current-turn Claude goal notice starts with Goal could not be achieved",
            Self::ClaudeClearedNotice => "newest current-turn Claude goal notice starts with Goal cleared",
            Self::ClaudeIndicatorWithoutGoal => "Claude indicator row directly above its composer has no goal and no current-turn goal notice",
        }
    }
}

/// Extracts provider-owned goal evidence from the current visible screen.
///
/// Goal status is read only from the provider's own status chrome next to its
/// composer, never from arbitrary transcript text: agent prose and tool output
/// routinely quote goal wording (`Goal paused`, `Pursuing goal (5m)`), and a
/// stale transcript row must not outrank the live footer. Each provider has an
/// anchor row located structurally relative to its composer; when the anchor
/// cannot be located (overlay, approval dialog, partial redraw) the result is
/// `Unknown` so the server can retain the previously confirmed phase.
///
/// See `docs/research/agent-goal-indicators.md` for the captured layouts.
pub fn goal_evidence_for_agent(class: &AgentClass, screen_text: &str) -> GoalEvidence {
    goal_evidence_for_agent_detailed(class, screen_text).evidence
}

pub fn goal_evidence_for_agent_detailed(
    class: &AgentClass,
    screen_text: &str,
) -> GoalClassification {
    // Resolved once per screen: a provider with no goal surface skips the
    // line collection entirely on every detection tick.
    let Some(goal_evidence_of_screen) = provider_goal_reader(class) else {
        return GoalClassification {
            evidence: GoalEvidence::Unknown,
            matched_line: None,
            matched_rule: None,
            matched_pattern: None,
        };
    };
    let lines: Vec<&str> = screen_text.lines().collect();
    goal_evidence_of_screen(&lines)
}

/// The provider-owned goal reader, or `None` for a provider that renders no
/// goal status at all.
fn provider_goal_reader(class: &AgentClass) -> Option<fn(&[&str]) -> GoalClassification> {
    match class {
        AgentClass::Codex => Some(codex_goal_classification),
        AgentClass::Claude => Some(claude_goal_classification),
        AgentClass::Antigravity | AgentClass::Other(_) => None,
    }
}

fn goal_classification(
    evidence: GoalEvidence,
    line: Option<&str>,
    matched_rule: Option<GoalEvidenceRule>,
    matched_pattern: Option<&'static str>,
) -> GoalClassification {
    GoalClassification {
        evidence,
        matched_line: line.map(bounded_terminal_evidence),
        matched_rule,
        matched_pattern,
    }
}

/// How far above Codex's footer its composer may start. The composer grows
/// with a multi-line draft; anything further away is not the live composer.
const CODEX_COMPOSER_SEARCH_ROWS: usize = 10;

/// Codex renders its status footer below the `›` composer. A separate
/// `? for shortcuts` hint row may follow it, so the status row is not always
/// the last non-blank screen row. The goal segment is right-pinned in the
/// status row: wide layouts truncate metadata on its left with `…`.
fn codex_goal_classification(lines: &[&str]) -> GoalClassification {
    let Some(footer) = codex_footer_row(lines) else {
        return goal_classification(GoalEvidence::Unknown, None, None, None);
    };
    let normalized_footer = footer.to_lowercase();
    if let Some((goal_state, marker)) = codex_footer_goal_state(&normalized_footer) {
        return goal_classification(
            GoalEvidence::State(goal_state),
            Some(footer),
            Some(GoalEvidenceRule::CodexFooterGoalSegment),
            Some(marker),
        );
    }
    // A goal-free footer is decisive only when it is recognizably Codex's
    // metadata status line. Popups that replace the footer (slash-command
    // lists, key hints under a selection menu) stay inconclusive so a
    // transient overlay never clears a confirmed goal.
    if is_codex_metadata_footer(&normalized_footer) {
        return goal_classification(
            GoalEvidence::Inactive,
            Some(footer),
            Some(GoalEvidenceRule::CodexMetadataFooterWithoutGoal),
            None,
        );
    }
    goal_classification(GoalEvidence::Unknown, None, None, None)
}

/// The status footer row, provided the live composer sits a few rows above it.
fn codex_footer_row<'screen>(lines: &[&'screen str]) -> Option<&'screen str> {
    let last_index = lines.iter().rposition(|line| !line.trim().is_empty())?;
    let footer_index = if lines[last_index]
        .trim_start()
        .starts_with("? for shortcuts")
    {
        (0..last_index)
            .rev()
            .find(|&index| !lines[index].trim().is_empty())?
    } else {
        last_index
    };
    let search_start = footer_index.saturating_sub(CODEX_COMPOSER_SEARCH_ROWS);
    lines[search_start..footer_index]
        .iter()
        .any(|line| is_codex_composer_row(line))
        .then_some(lines[footer_index])
}

/// The composer row starts with `›`. Numbered menu options use the same
/// selection glyph (`› 1. Trust and continue`) and are rejected so a modal's
/// hint row is not mistaken for the footer.
fn is_codex_composer_row(line: &str) -> bool {
    let Some(after_glyph) = line.trim_start().strip_prefix('›') else {
        return false;
    };
    let content = after_glyph.trim_start();
    let digit_count = content.chars().take_while(char::is_ascii_digit).count();
    !(digit_count > 0 && content[digit_count..].starts_with('.'))
}

/// Every goal phase Codex renders in its footer, as extracted from the Codex
/// CLI 0.156 binary and confirmed live where noted in the research document.
/// Only the rightmost marker counts: the goal segment is the footer's final
/// status segment.
fn codex_footer_goal_state(normalized_footer: &str) -> Option<(GoalState, &'static str)> {
    const ELAPSED_MARKERS: [(&str, GoalState); 3] = [
        ("pursuing goal (", GoalState::Active),
        ("goal achieved (", GoalState::Reached),
        // Budget-limited goals: the thread's token budget ran out.
        ("goal unmet (", GoalState::UsageLimited),
    ];
    const EXACT_MARKERS: [(&str, GoalState); 4] = [
        ("goal paused (/goal resume)", GoalState::Paused),
        ("goal stalled (/goal resume)", GoalState::Blocked),
        // Older Codex releases named the stalled phase "blocked".
        ("goal blocked (/goal resume)", GoalState::Blocked),
        (
            "goal hit usage limits (/goal resume)",
            GoalState::UsageLimited,
        ),
    ];

    let elapsed_matches = ELAPSED_MARKERS.iter().filter_map(|(marker, goal_state)| {
        rightmost_segment_start(normalized_footer, marker)
            .filter(|&index| has_elapsed_token_after(normalized_footer, index + marker.len()))
            .map(|index| (index, *goal_state, *marker))
    });
    let exact_matches = EXACT_MARKERS.iter().filter_map(|(marker, goal_state)| {
        rightmost_segment_start(normalized_footer, marker)
            .map(|index| (index, *goal_state, *marker))
    });
    elapsed_matches
        .chain(exact_matches)
        .max_by_key(|(index, _, _)| *index)
        .map(|(_, goal_state, marker)| (goal_state, marker))
}

/// The last occurrence of `marker` that begins a word, so `repursuing goal (`
/// cannot match inside a longer token.
fn rightmost_segment_start(line: &str, marker: &str) -> Option<usize> {
    line.rmatch_indices(marker)
        .map(|(index, _)| index)
        .find(|&index| {
            line[..index]
                .chars()
                .next_back()
                .is_none_or(|character| !character.is_alphanumeric())
        })
}

/// Accepts `16m)`, `1h 5m)`, `45s)` — a digit-bearing elapsed duration closed
/// by a parenthesis.
fn has_elapsed_token_after(line: &str, duration_start: usize) -> bool {
    let tail = &line[duration_start..];
    let Some(closing_parenthesis) = tail.find(')') else {
        return false;
    };
    let duration = &tail[..closing_parenthesis];
    duration.chars().any(|character| character.is_ascii_digit())
        && duration.chars().all(|character| {
            character.is_ascii_digit()
                || character.is_ascii_whitespace()
                || matches!(character, '.' | ':' | 'd' | 'h' | 'm' | 's')
        })
}

/// Codex's status line is a `·`-separated metadata row that carries at least
/// one of its run-state or context items.
fn is_codex_metadata_footer(normalized_footer: &str) -> bool {
    const STATUS_ITEMS: [&str; 7] = [
        "context", "% left", "ready", "working", "idle", "waiting", "thinking",
    ];
    normalized_footer.contains(" · ")
        && STATUS_ITEMS
            .iter()
            .any(|item| normalized_footer.contains(item))
}

/// How far above Claude Code's indicator row the current turn's closing
/// notices are searched. The turn summary, a goal notice, and an optional
/// feedback box fit well inside this bound.
const CLAUDE_TURN_END_SEARCH_ROWS: usize = 30;

/// Claude Code renders `◎ /goal active (2m)` right-aligned on the indicator
/// row above the composer, or below its permission-mode footer, while set.
/// That row cannot express any other phase, so the closing notices of the
/// current turn — the rows between the indicator and the last user prompt —
/// refine it: `Goal paused · <reason>` while the indicator persists, and
/// `Goal achieved` / `Goal could not be achieved` / `Goal cleared` once it is
/// gone.
fn claude_goal_classification(lines: &[&str]) -> GoalClassification {
    let Some((indicator_index, notice_anchor)) = claude_indicator_row_index(lines) else {
        return goal_classification(GoalEvidence::Unknown, None, None, None);
    };
    let indicator = lines[indicator_index];
    let turn_end = claude_turn_end_goal_notice(lines, notice_anchor);
    if claude_indicator_shows_goal(indicator) {
        return match turn_end {
            Some((ClaudeGoalNotice::Paused(goal_state), line)) => goal_classification(
                GoalEvidence::State(goal_state),
                Some(line),
                Some(GoalEvidenceRule::ClaudePausedNotice),
                Some("goal paused"),
            ),
            _ => goal_classification(
                GoalEvidence::State(GoalState::Active),
                Some(indicator),
                Some(GoalEvidenceRule::ClaudeGoalIndicator),
                Some("/goal active"),
            ),
        };
    }
    match turn_end {
        Some((ClaudeGoalNotice::Achieved, line)) => goal_classification(
            GoalEvidence::State(GoalState::Reached),
            Some(line),
            Some(GoalEvidenceRule::ClaudeAchievedNotice),
            Some("goal achieved"),
        ),
        Some((ClaudeGoalNotice::Failed, line)) => goal_classification(
            GoalEvidence::State(GoalState::Blocked),
            Some(line),
            Some(GoalEvidenceRule::ClaudeFailedNotice),
            Some("goal could not be achieved"),
        ),
        Some((ClaudeGoalNotice::Cleared, line)) => goal_classification(
            GoalEvidence::Inactive,
            Some(line),
            Some(GoalEvidenceRule::ClaudeClearedNotice),
            Some("goal cleared"),
        ),
        // A notice that the goal is still running (or paused) without its
        // indicator is a redraw in progress, not proof the goal ended.
        Some((ClaudeGoalNotice::Running | ClaudeGoalNotice::Paused(_), _)) => {
            goal_classification(GoalEvidence::Unknown, None, None, None)
        }
        None => goal_classification(
            GoalEvidence::Inactive,
            Some(indicator),
            Some(GoalEvidenceRule::ClaudeIndicatorWithoutGoal),
            None,
        ),
    }
}

/// Locate the status row without allowing conversation text to act as chrome.
fn claude_indicator_row_index(lines: &[&str]) -> Option<(usize, usize)> {
    let composer_index = (2..lines.len()).rev().find(|&index| {
        lines[index].trim_start().starts_with('❯') && is_horizontal_rule(lines[index - 1])
    })?;
    let notice_anchor = composer_index - 2;
    if lines
        .get(composer_index + 1)
        .is_some_and(|line| is_horizontal_rule(line))
        && lines
            .get(composer_index + 2)
            .is_some_and(|line| line.contains("shift+tab to cycle"))
        && lines.get(composer_index + 3).is_some_and(|line| {
            line.trim_start().starts_with('◎') && claude_indicator_shows_goal(line)
        })
    {
        return Some((composer_index + 3, notice_anchor));
    }
    Some((notice_anchor, notice_anchor))
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 10 && trimmed.chars().all(|character| character == '─')
}

/// The indicator may share its row with other right-aligned status items
/// (`● high · /effort · ◎ /goal active (3m)`), so it is matched as that row's
/// final segment.
fn claude_indicator_shows_goal(indicator: &str) -> bool {
    let normalized = indicator.trim_end().to_lowercase();
    if normalized.ends_with("/goal active") {
        return true;
    }
    rightmost_segment_start(&normalized, "/goal active (").is_some_and(|index| {
        let duration_start = index + "/goal active (".len();
        has_elapsed_token_after(&normalized, duration_start)
            && normalized[duration_start..]
                .find(')')
                .is_some_and(|offset| normalized[duration_start + offset + 1..].trim().is_empty())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeGoalNotice {
    Paused(GoalState),
    Achieved,
    Failed,
    Cleared,
    /// `Goal set:` or `Goal not yet met… continuing`: the goal is running.
    Running,
}

/// The newest goal notice of the current turn, scanning upward from the
/// indicator row. The scan stops at the previous user prompt (`❯ text`), at
/// any later assistant message (`● text` that is not itself a goal notice),
/// and at a live spinner row, because each of those proves the agent has
/// moved past an older notice.
fn claude_turn_end_goal_notice<'screen>(
    lines: &[&'screen str],
    indicator_index: usize,
) -> Option<(ClaudeGoalNotice, &'screen str)> {
    let search_start = indicator_index.saturating_sub(CLAUDE_TURN_END_SEARCH_ROWS);
    for line in lines[search_start..indicator_index].iter().rev() {
        let trimmed = line.trim_start();
        let normalized = normalize_goal_status_line(line);
        if let Some(notice) = claude_goal_notice(&normalized) {
            return Some((notice, line));
        }
        let is_user_prompt = trimmed.starts_with('❯');
        let is_assistant_message = trimmed.starts_with('●');
        if is_user_prompt || is_assistant_message || is_live_status_line(line) {
            return None;
        }
    }
    None
}

fn claude_goal_notice(normalized: &str) -> Option<ClaudeGoalNotice> {
    if normalized.starts_with("goal paused") {
        let goal_state = if normalized.contains("usage limit") {
            GoalState::UsageLimited
        } else {
            GoalState::Paused
        };
        return Some(ClaudeGoalNotice::Paused(goal_state));
    }
    if normalized.starts_with("goal achieved") {
        return Some(ClaudeGoalNotice::Achieved);
    }
    if normalized.starts_with("goal could not be achieved") {
        return Some(ClaudeGoalNotice::Failed);
    }
    if normalized.starts_with("goal cleared") {
        return Some(ClaudeGoalNotice::Cleared);
    }
    if normalized.starts_with("goal set:") || normalized.starts_with("goal not yet met") {
        return Some(ClaudeGoalNotice::Running);
    }
    None
}

/// Normalizes case and removes decoration only from the beginning of a line.
fn normalize_goal_status_line(line: &str) -> String {
    line.trim()
        .trim_start_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase()
}

/// Requires a marker to begin at the normalized line start or after an actual
/// footer-segment delimiter. Whitespace alone is intentionally insufficient:
/// normal transcript prose can quote the exact visible status phrase.
fn has_status_boundary_before(line: &str, marker_index: usize) -> bool {
    marker_index == 0
        || line[..marker_index]
            .trim_end()
            .chars()
            .next_back()
            .is_some_and(|character| matches!(character, '·' | '│' | '|' | '•' | '—' | '–' | '…'))
}

/// A completed Claude turn supersedes status chrome above its summary, not
/// the summary itself: it can still report background work after the turn.
/// This is a text-order boundary, not a goal-state or task-delivery decision.
/// Other identified providers retain their own existing status semantics.
fn current_status_text<'screen>(
    class: Option<&AgentClass>,
    screen_text: &'screen str,
) -> &'screen str {
    if !matches!(class, None | Some(AgentClass::Claude)) {
        return screen_text;
    }
    // The composer is separated from conversation/status rows by a horizontal
    // rule. Rows below it are configurable footer content, not live activity.
    // Requiring that separator avoids treating an approval menu's cursor as
    // the composer. Approval recognition still receives the complete screen.
    let mut previous_was_separator = false;
    let mut offset = 0;
    let mut footer_start = None;
    for line in screen_text.split_inclusive('\n') {
        if previous_was_separator && line.trim_start().starts_with('❯') {
            footer_start = Some(offset);
        }
        let trimmed = line.trim();
        previous_was_separator =
            trimmed.chars().count() >= 3 && trimmed.chars().all(|character| character == '─');
        offset += line.len();
    }
    let screen_text = &screen_text[..footer_start.unwrap_or(screen_text.len())];
    let mut start = screen_text.len();
    for line in screen_text.split_inclusive('\n').rev() {
        start -= line.len();
        if is_claude_completed_turn_status_line(line) {
            return &screen_text[start..];
        }
    }
    screen_text
}

/// Recognizes the supplied Claude summary shape, without enumerating verbs:
/// `✻ <word> for <duration> [· done <12-hour clock>] [· N ... still running]`.
/// A prose mention, an individual `● Agent ... finished` event, or an
/// incomplete/unknown suffix is not evidence that earlier waits ended.
/// An exact verbatim copy of terminal chrome is indistinguishable in plain
/// text; this predicate is not proof of provider provenance by itself.
fn is_claude_completed_turn_status_line(line: &str) -> bool {
    let Some(body) = line.trim().strip_prefix("✻ ") else {
        return false;
    };
    let mut segments = body.split('·');
    let Some(header) = segments.next() else {
        return false;
    };
    let mut words = header.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    if !verb.bytes().all(|byte| byte.is_ascii_alphabetic()) || words.next() != Some("for") {
        return false;
    }
    let Some(first_duration) = words.next() else {
        return false;
    };
    if !is_claude_summary_duration(first_duration) || !words.all(is_claude_summary_duration) {
        return false;
    }
    segments.all(|segment| {
        let segment = segment.trim();
        is_claude_summary_done_time(segment) || is_background_task_wait_line(segment)
    })
}

fn is_claude_summary_duration(token: &str) -> bool {
    let Some(digits) = token.strip_suffix(['h', 'm', 's']) else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_claude_summary_done_time(segment: &str) -> bool {
    let mut words = segment.split_whitespace();
    if words.next() != Some("done") {
        return false;
    }
    let Some(clock) = words.next() else {
        return false;
    };
    let Some((hour, minute)) = clock.split_once(':') else {
        return false;
    };
    let Some(period) = words.next() else {
        return false;
    };
    (1..=2).contains(&hour.len())
        && hour.bytes().all(|byte| byte.is_ascii_digit())
        && hour
            .parse::<u8>()
            .is_ok_and(|hour| (1..=12).contains(&hour))
        && minute.len() == 2
        && minute.bytes().all(|byte| byte.is_ascii_digit())
        && minute.parse::<u8>().is_ok_and(|minute| minute < 60)
        && (period.eq_ignore_ascii_case("AM") || period.eq_ignore_ascii_case("PM"))
        && words.next().is_none()
}

/// True if a line reads as "the agent is waiting on background
/// subagents/tasks it dispatched" -- e.g. Claude Code's
/// `"✻ Waiting for 2 background agents to finish"`. Requires "waiting for"
/// together with "background" and either "agent" or "task" (all
/// case-insensitive) rather than any one of those words alone: normal agent
/// prose routinely says "waiting for" or "background" in an unrelated
/// sentence, but the combination only shows up as this specific status
/// line. Not tied to a particular agent CLI's exact wording -- any agent
/// (Claude Code today; Codex CLI's own subagent feature may grow an
/// equivalent status line) that renders this combination is classified the
/// same way, per this crate's registry-over-branching convention.
fn looks_like_background_wait_line(screen_text: &str) -> bool {
    screen_text.lines().any(is_background_wait_line)
}

/// The single-line rule behind [`looks_like_background_wait_line`], shared
/// with `activity_evidence_line` so the reported evidence line is always the
/// line the classifier itself matched.
fn is_background_wait_line(line: &str) -> bool {
    // Use to_ascii_lowercase() for ASCII terminal output (faster than to_lowercase() for typical case)
    let lower = line.to_ascii_lowercase();
    if !normalize_goal_status_line(line).starts_with("waiting for ") {
        return false;
    }
    // Claude Code words the same blocked-on-dispatched-work state two ways:
    // "Waiting for 2 background agents to finish" and, for a dynamic workflow
    // script, "Waiting for 1 dynamic workflow to finish" (no "background"
    // or "agent"). Both are an actively blocked turn, so both qualify; the
    // workflow form additionally requires the "to finish" tail so prose that
    // merely mentions a workflow does not match.
    let names_background_work =
        lower.contains("background") && (lower.contains("agent") || lower.contains("task"));
    let names_workflow = lower.contains("workflow") && lower.contains("to finish");
    names_background_work || names_workflow
}

/// The `WORKING_MARKER` rule as a per-line predicate, so evidence recovery
/// runs the same test the classifier ran over the whole screen. The marker
/// contains no newline, so a screen-wide `contains` match always lies inside
/// exactly one line.
fn is_interrupt_marker_line(line: &str) -> bool {
    line.contains(WORKING_MARKER)
}

/// True if a line reads as Claude Code's own "N background thing(s) still
/// executing" indicator -- e.g. `"✻ Cogitated for 3m 11s · 1 shell still
/// running"`, or `"✻ Cooked for 3m 6s · done 7:00 PM · 1 monitor still
/// running"`. Claude Code appends this suffix to its completed-turn summary
/// line when something it started in the background (a shell command, a
/// monitor, ...) is still executing after the foreground turn ended; that
/// summary line otherwise reads as finished/idle (see
/// `looks_like_live_status_line`'s doc comment on the same "Cogitated for
/// Ns" shape). Without this check a pane with real work still in flight
/// would misreport as idle, and the server's `promote_to_done` would mark
/// it `Done` -- exactly the "shows finished in the sidebar while still
/// running" report this exists to fix.
///
/// Deliberately noun-agnostic (checks for a bare digit count alongside
/// "still running", not a specific word like "shell") rather than a
/// hardcoded keyword list: Claude Code has already been observed using more
/// than one noun for this same shape ("shell", "monitor"), and a fixed
/// keyword list would need a code change every time its wording drifts
/// again. Requires the literal phrase "still running" together with a bare
/// numeric token (e.g. "1", "3") rather than either alone, since "running"
/// alone appears constantly in ordinary agent prose -- same residual-risk
/// tradeoff `looks_like_background_wait_line` already accepts for its own
/// word combination.
fn looks_like_background_task_wait_line(screen_text: &str) -> bool {
    screen_text.lines().any(is_background_task_wait_line)
}

/// The single-line rule behind [`looks_like_background_task_wait_line`].
fn is_background_task_wait_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("still running")
        && lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|token| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit()))
}

/// True if any line looks like an in-progress Claude status line: a spinner
/// glyph, an activity label ending in an ellipsis, and parenthesized metadata
/// containing an elapsed-time token (e.g. "6s", "12m"). This is the structural
/// convention observed in real Claude Code output -- a present-tense
/// whimsical verb ending in '…' plus a live elapsed-time counter, e.g.
/// `"✢ Moonwalking… (running stop hooks… 1/2 · 6s · ↓ 4 tokens)"` -- and
/// it survives whichever silly verb happens to be showing, unlike trying
/// to match exact wording. It's also distinct from the *finished*-turn
/// summary line Claude Code prints once a turn completes (e.g.
/// `"✻ Cogitated for 10s"`), which uses past tense "for Ns" with no
/// ellipsis, so it won't be mistaken for still-working.
fn looks_like_live_status_line(screen_text: &str) -> bool {
    screen_text.lines().any(is_live_status_line)
}

/// The single-line rule behind [`looks_like_live_status_line`].
fn is_live_status_line(line: &str) -> bool {
    // Claude's spinner is terminal chrome, not an arbitrary prose ellipsis.
    // In particular, custom status footers can contain both truncated text
    // and ages such as `first seen 4m …` while the composer is idle.
    let mut characters = line.trim().chars();
    if !characters
        .next()
        .is_some_and(|character| matches!(character, '·' | '✢' | '✳' | '✶' | '∗' | '✻' | '✽'))
    {
        return false;
    }
    is_live_status_body(characters.as_str())
}

/// ASCII `*` is also a Markdown bullet, so accept it only at Claude's
/// composer boundary instead of anywhere in the transcript.
fn claude_ascii_live_status_line(screen_text: &str) -> Option<&str> {
    let lines: Vec<&str> = screen_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    // The composer's top rule is the last rule followed by the `❯` prompt row
    // (or, when the caller already cut the screen at the composer, the final
    // line). Rules below the prompt row and footer chrome are skipped.
    let top_rule = (1..lines.len()).rev().find(|&index| {
        is_horizontal_rule(lines[index])
            && match lines.get(index + 1) {
                Some(next) => next.trim_start().starts_with('❯'),
                None => !lines[index - 1].trim_start().starts_with('❯'),
            }
    })?;
    let line = lines[top_rule - 1];
    let body = line.trim().strip_prefix('*')?;
    is_live_status_body(body).then_some(line)
}

fn is_live_status_body(body: &str) -> bool {
    if !body.starts_with(char::is_whitespace) {
        return false;
    }
    let Some((label, metadata)) = body.trim_start().split_once('…') else {
        return false;
    };
    let metadata = metadata.trim();
    !label.is_empty()
        && label
            .chars()
            .all(|character| character.is_alphabetic() || character == ' ')
        && metadata.starts_with('(')
        && metadata
            .split(|character: char| character.is_whitespace() || character == '·')
            .any(is_elapsed_time_token)
}

/// True when Codex's visible status line explicitly names an active turn.
///
/// Codex keeps completed timing summaries on screen, often alongside an
/// ellipsis and an elapsed-time token. Requiring a present-tense activity word
/// prevents those historical rows from being mistaken for a live turn.
///
/// The activity word must open a footer *segment*, not just the whole line:
/// real captured Codex chrome renders it either flush left
/// (`"Thinking... (esc to interrupt) · 12s"`) or after a leading glyph
/// (`"• Working (18m 26s • esc to interrupt)"`, see
/// `tests/fixtures/codex_goal_active_wide_footer.txt`). A bare `starts_with`
/// check only catches the first shape; reusing `has_status_boundary_before`
/// (the footer-segment boundary rule shared with other status chrome)
/// catches both while still rejecting the word mid-sentence or embedded in a
/// longer word (e.g. "regenerating").
fn looks_like_codex_live_status_line(screen_text: &str) -> bool {
    screen_text.lines().any(is_codex_live_status_line)
}

/// The single-line rule behind [`looks_like_codex_live_status_line`].
fn is_codex_live_status_line(line: &str) -> bool {
    // Use to_ascii_lowercase() for ASCII terminal output; cache once per line
    let lower = line.trim().to_ascii_lowercase();
    let names_active_turn = ["thinking", "working", "generating", "planning", "running"]
        .iter()
        .any(|marker| {
            // Every occurrence is checked, not just the first: prose earlier
            // on the same line can legitimately contain the activity word
            // without a segment boundary ("tests are running fine ·
            // Running… (5m)"), and stopping at that first failed occurrence
            // would misclassify a live turn as idle.
            lower
                .match_indices(*marker)
                .any(|(marker_index, _)| has_status_boundary_before(&lower, marker_index))
        });
    names_active_turn
        && (lower.contains('…') || lower.contains("..."))
        && lower
            .split(|character: char| character.is_whitespace() || character == '·')
            .any(is_elapsed_time_token)
}

/// True if `token` looks like an elapsed-time reading: one or more ASCII
/// digits immediately followed by a single 's' or 'm' unit suffix and
/// nothing else (so "6s" and "12m" match, but "s" or "class" don't).
fn is_elapsed_time_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| !c.is_alphanumeric());
    let Some(digits) = trimmed.strip_suffix(['s', 'm']) else {
        return false;
    };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// True if a line looks like a yes/no question: ends in '?' and mentions
/// "yes"/"no" as whole words (case-insensitive), not substrings — so
/// "...does that make sense or not?" (which contains "not", not "no") and
/// "...is that known?" don't false-match.
///
/// Deliberately does NOT treat "some line has the word Yes" plus "some
/// other line has the word No" *anywhere on screen* as a prompt: normal
/// agent prose routinely contains both words in unrelated sentences (a
/// pros/cons recap, a "Yes, ... No further changes needed" aside), and a
/// numbered "1. Yes" / "2. No" style menu is already caught by
/// `looks_like_selection_prompt`, which additionally requires a selection
/// cursor.
fn looks_like_confirmation_prompt(screen_text: &str) -> bool {
    screen_text.lines().any(is_confirmation_prompt_line)
}

/// The single-line rule behind [`looks_like_confirmation_prompt`].
fn is_confirmation_prompt_line(line: &str) -> bool {
    let trimmed = line.trim_end();
    if !trimmed.ends_with('?') {
        return false;
    }
    // Split on non-alphanumeric boundaries so "yes"/"no" are matched as whole
    // words -- a naive substring check (" yes"/" no") false-positives on
    // ordinary words like "yesterday" or "nothing"/"not"/"now"/"north".
    let mut has_yes_word = false;
    let mut has_no_word = false;
    for word in trimmed.split(|character: char| !character.is_alphanumeric()) {
        if word.eq_ignore_ascii_case("yes") {
            has_yes_word = true;
        } else if word.eq_ignore_ascii_case("no") {
            has_no_word = true;
        }
    }
    has_yes_word && has_no_word
}

/// Captured live from Claude Code 2.1.283 in a fresh folder with a harmless
/// project permission rule. Both choices and the safety-check heading are
/// required before declaring a blocked interstitial. No input is ever sent
/// to answer it automatically.
fn looks_like_claude_folder_trust_prompt(screen_text: &str) -> bool {
    screen_text.contains("Quick safety check:")
        && screen_text.contains("Yes, I trust this folder")
        && screen_text.contains("No, continue without these permissions")
}

fn is_claude_folder_trust_choice_line(line: &str) -> bool {
    line.contains("Yes, I trust this folder")
}

/// Every glyph an agent CLI marks its currently-selected option with.
///
/// `❯` (U+276F) is what Claude Code and Codex's approval dialogs render;
/// `›` (U+203A) is what Codex's numbered-choice modals use -- the same glyph
/// its composer draws, which is precisely why a numbered option line has to be
/// distinguished from a composer line rather than from the glyph alone (see
/// `screen_has_empty_codex_composer_at_cursor`). Recognizing only the first
/// glyph left a whole family of real Codex modals classified `Idle`, i.e.
/// silently not reported as blocked on the user, whenever their footer hint
/// was absent or scrolled away.
const SELECTION_CURSORS: &[char] = &['\u{276f}', '\u{203a}'];

/// True if the screen looks like a general multiple-choice / selection
/// prompt -- not necessarily yes/no -- e.g. Claude Code's numbered option
/// menus with a selection cursor on the currently-selected line and a footer
/// hint like "Enter to select · ↑/↓ to navigate · Esc to cancel". Either
/// of two independent signals is enough:
///
/// - A footer hint line naming both a confirm/select action and a cancel
///   action -- that exact combination of phrasing only shows up as
///   interactive-prompt chrome, never in normal command output.
/// - At least two numbered option lines (e.g. "1. Source only", "  2. Write
///   full list to file") where at least one of them is itself prefixed by a
///   [`SELECTION_CURSORS`] cursor -- matching how the fixtures actually render
///   it (`"❯ 1. Source only"`). Requiring the cursor to prefix an option
///   line specifically (not merely appear *somewhere* on screen) keeps
///   this from firing when an agent's own numbered analysis (e.g. "1.
///   Findings list page...", "2. Finding detail page...") shares a screen
///   with an unrelated `❯` glyph -- a Starship-themed shell prompt uses
///   that exact character, and it doesn't mean the numbered lines above it
///   are a selection menu.
fn looks_like_selection_prompt(screen_text: &str) -> bool {
    // Check for the selection footer first: it is a single-line signal, so it
    // can answer without counting option lines across the whole screen.
    if screen_text.lines().any(is_selection_footer_line) {
        return true;
    }

    let mut numbered_option_lines = 0_usize;
    let mut has_cursor_on_option_line = false;
    for line in screen_text.lines() {
        if !is_numbered_option_line(line) {
            continue;
        }
        numbered_option_lines += 1;
        has_cursor_on_option_line |= starts_with_selection_cursor(line);
    }
    numbered_option_lines >= 2 && has_cursor_on_option_line
}

/// How many rows above the footer hint a dialog's "Chat about this" option may
/// sit. Claude Code's question dialog is a header, a question, up to four
/// options with descriptions, then the two fixed trailing options.
const QUESTION_DIALOG_OPTION_WINDOW: usize = 12;

/// True if the screen ends in Claude Code's question dialog (AskUserQuestion):
/// the last non-blank row is the "Enter to select ... Esc to cancel" hint and
/// a numbered "Chat about this" option sits just above it. Both are fixed
/// dialog chrome, so together they are strong enough to outrank stale working
/// markers; anchoring to the bottom keeps a transcript that merely quotes the
/// dialog from matching.
fn looks_like_bottom_anchored_question_dialog(screen_text: &str) -> bool {
    let mut rows = screen_text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty());
    if !rows.next().is_some_and(is_selection_footer_line) {
        return false;
    }
    rows.take(QUESTION_DIALOG_OPTION_WINDOW).any(|line| {
        is_numbered_option_line(line) && line.to_ascii_lowercase().contains("chat about this")
    })
}

/// The per-line half of [`looks_like_selection_prompt`]: either signal, on
/// this one line. Used to recover the evidence line for a
/// `SelectionPrompt` classification.
fn is_selection_prompt_line(line: &str) -> bool {
    is_selection_footer_line(line)
        || (is_numbered_option_line(line) && starts_with_selection_cursor(line))
}

/// True if `line` is an interactive prompt's footer hint -- it names both a
/// confirm/select action and a cancel action.
fn is_selection_footer_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let names_a_confirm_action =
        lower.contains("to select") || lower.contains("to confirm") || lower.contains("to choose");
    names_a_confirm_action && lower.contains("cancel")
}

/// True if `line`'s first non-blank character is a selection cursor.
fn starts_with_selection_cursor(line: &str) -> bool {
    line.trim_start().starts_with(SELECTION_CURSORS)
}

/// True if `line` starts (after an optional selection cursor and leading
/// whitespace) with a small integer followed by `". "` -- e.g. "1. Source
/// only" or "  2. Write full list to file".
fn is_numbered_option_line(line: &str) -> bool {
    let trimmed = line
        .trim_start()
        .trim_start_matches(SELECTION_CURSORS)
        .trim_start();
    // `None` here means the line is nothing but digits, which cannot be
    // followed by ". " either -- both cases correctly answer "not an option".
    let digits_end = trimmed
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(0);
    if digits_end == 0 {
        return false;
    }
    trimmed[digits_end..].starts_with(". ")
}

/// Refreshes the system-wide process list (pid/parent/name only) on the
/// given `System`. Call this once per detection tick (shared across all
/// panes), not once per pane -- the tick's timing/scheduling/adaptive
/// backoff is the caller's responsibility, not this crate's.
///
/// Deliberately cheap: `identify_agent`'s tree walk needs pid/parent chains,
/// process names, and the command line. `cwd` and `environ` are per-process
/// filesystem reads (`readlink`/`open`+`read` under `/proc`) and cost
/// proportionally to *every* process on the machine if fetched here --
/// entirely wasted on the >99% of processes that are never an agent CLI.
/// Session-ID discovery (which does need those fields, scoped to just the one
/// matched pid) is app-level orchestration that lives above this crate.
///
/// The command line is the exception, and it is not optional: a CLI installed
/// as a shebang script is reported by macOS under its *interpreter's* name, so
/// without arguments there is nothing left to recognise `claude` or `codex` by
/// there (see `identifying_process_names`). `OnlyIfNotSet` keeps that cheap --
/// a process's arguments never change, so this reads them once per process
/// rather than on every tick.
pub fn refresh(system: &mut System) {
    configure_process_refresh();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, detection_refresh_kind());
}

/// [`refresh`], restricted to `process_ids`, with the same per-process facts.
///
/// The caller decides which PIDs matter (new, exited, reused, and the panes'
/// own process subtrees); every other entry of `system` is left as it was.
/// A listed PID that no longer exists is removed from `system`, and a listed
/// PID now owned by a different process (a changed start time) is re-read as
/// a new process, so callers must list exited PIDs explicitly for them to
/// disappear.
pub fn refresh_processes(system: &mut System, process_ids: &[Pid]) {
    configure_process_refresh();
    if process_ids.is_empty() {
        return;
    }
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(process_ids),
        true,
        detection_refresh_kind(),
    );
}

fn detection_refresh_kind() -> ProcessRefreshKind {
    // macOS keeps a process's name and first-read arguments for its whole
    // life (sysinfo only re-reads them when the start second changes; on Linux
    // the name is likewise fixed at first read and argv is `OnlyIfNotSet`, so
    // the server re-reads argv of young processes itself, see
    // `ilium-server` `plan_settling`), so a
    // pane process first observed between `fork` and `exec` -- still wearing
    // the server's identity -- would never be recognised as the agent it
    // becomes. Re-reading the arguments each tick repairs that; matching falls
    // back to `argv[0]`, so the stale name no longer matters. Linux gets the
    // same repair, scoped to young processes, from the server.
    let command_line_refresh = if cfg!(target_os = "macos") {
        UpdateKind::Always
    } else {
        UpdateKind::OnlyIfNotSet
    };
    // Without `without_tasks`, Linux lists every thread of every process as
    // its own entry: on a workstation running a hundred agents (10-30 threads
    // each) that multiplies the host scan several times over, and detection
    // never needs threads -- agents are identified by their process.
    ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cmd(command_line_refresh)
}

/// Every process reachable from `roots` through parent links in `index`,
/// roots included. Used to choose which processes a scoped refresh re-reads.
pub fn process_subtree(index: &ProcessChildrenIndex, roots: &[Pid]) -> Vec<Pid> {
    let mut seen: HashSet<Pid> = HashSet::with_capacity(roots.len());
    let mut stack: Vec<Pid> = Vec::with_capacity(roots.len());
    for root in roots {
        if seen.insert(*root) {
            stack.push(*root);
        }
    }
    while let Some(pid) = stack.pop() {
        for child in index.children_of(pid) {
            if seen.insert(*child) {
                stack.push(*child);
            }
        }
    }
    let mut subtree: Vec<Pid> = seen.into_iter().collect();
    subtree.sort_unstable();
    subtree
}

/// A parent-pid -> direct-children-pids adjacency, built once from an
/// already-[`refresh`]ed `System` and then reused across every pane's
/// [`identify_agent_with_extra`] call within the same detection tick.
///
/// Building this costs one pass over every process on the machine --
/// exactly the same total cost `identify_agent_with_extra` used to pay on
/// its own, *per pane*, every tick (it used to scan
/// `system.processes().values()` in full, once for each due pane). Since
/// the caller (`ilium-server`'s detection loop) builds one of these per
/// tick and shares it across every due pane, the per-tick cost drops from
/// O(due_panes * total_processes) to O(total_processes + due_panes *
/// average_descendant_count) -- each pane's own walk (see
/// [`identify_agent_with_extra`]) only ever visits processes actually
/// reachable as descendants of that pane's shell, not the whole system
/// table.
pub struct ProcessChildrenIndex(HashMap<Pid, Vec<Pid>>);

/// One registry match with the exact signature retained for diagnostics.
struct AgentProcessMatch {
    class: AgentClass,
    matched_signature: String,
}

impl ProcessChildrenIndex {
    /// Builds the index from `system`'s current process snapshot. `system`
    /// must already have been [`refresh`]ed -- this reads whatever
    /// pid/parent pairs are already populated, it does not refresh
    /// anything itself.
    pub fn build(system: &System) -> Self {
        let mut index: HashMap<Pid, Vec<Pid>> = HashMap::new();
        for process in system.processes().values() {
            if let Some(parent_pid) = process.parent() {
                index.entry(parent_pid).or_default().push(process.pid());
            }
        }
        Self(index)
    }

    /// The direct children of `pid` per this snapshot, or an empty slice
    /// if `pid` has none (or isn't a parent of anything in this snapshot).
    fn children_of(&self, pid: Pid) -> &[Pid] {
        self.0.get(&pid).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// Given the OS pid of a pane's directly-spawned child (typically the
/// user's shell), walks the process tree looking for a descendant process
/// whose name matches a known agent CLI signature (see
/// `BuiltinAgentProvider::ALL` and [`GENERIC_AGENT_SIGNATURES`]), and
/// returns the best-ranked match: the shallowest one, preferring a process
/// recognized by its own kernel name over one recognized only through an
/// interpreter's argv, and breaking a remaining tie by lowest pid. See
/// [`identify_agent_with_extra`] for exactly how that ranking bounds the walk.
///
/// Returns `None` if no descendant process matches.
///
/// Takes `&System` (already refreshed by the caller via [`refresh`], or
/// equivalent) rather than owning any refresh itself -- session-ID
/// discovery, which does need a targeted `cwd`/`environ` refresh on the
/// matched pid, is the caller's job.
///
/// Builds its own one-shot [`ProcessChildrenIndex`] internally -- fine for
/// a single call (e.g. this crate's own tests, or a caller checking just
/// one pane), but a caller classifying many panes against the same
/// refreshed `System` in one pass should build a `ProcessChildrenIndex`
/// once and call [`identify_agent_with_extra`] directly instead of this
/// wrapper, so that index-building cost is only paid once, not once per
/// pane. See `ilium-server::detection::run_due_panes`.
pub fn identify_agent(system: &System, shell_pid: Pid) -> Option<AgentIdentity> {
    let children_index = ProcessChildrenIndex::build(system);
    identify_agent_with_extra(system, shell_pid, &children_index, &[])
}

/// Same as [`identify_agent`], but also checks `extra_signatures` (e.g.
/// user-configured `[[detection.custom_signatures]]` entries) alongside
/// the built-in `BuiltinAgentProvider::ALL` and [`GENERIC_AGENT_SIGNATURES`]
/// tables -- the registry-driven
/// extension point `CLAUDE.md`'s layering rule calls for, rather than a
/// second, parallel matching code path for config-provided signatures.
///
/// Walks *only* the descendants of `shell_pid`, breadth-first over
/// `children_index` (see [`ProcessChildrenIndex`]) -- never the full
/// `system.processes()` table -- so this call's cost scales with how many
/// processes actually descend from this one pane's shell, not with how
/// many processes are running on the machine as a whole.
/// Ranking key plus payload for the best candidate seen so far in
/// [`identify_agent_with_extra`]'s walk: `(is_interpreted, depth, pid)` is
/// compared lexicographically, then the matched process's pid, its matched
/// name, and the registry match that recognized it.
type BestAgentMatch = ((bool, usize, u32), Pid, String, AgentProcessMatch);

pub fn identify_agent_with_extra(
    system: &System,
    shell_pid: Pid,
    children_index: &ProcessChildrenIndex,
    extra_signatures: &[AgentSignature],
) -> Option<AgentIdentity> {
    identify_agent_with_extra_excluding(system, shell_pid, children_index, extra_signatures, &[])
}

/// Skip only previously observed interpreter launchers, never their children.
/// Exact process births fence PID reuse; native exec on the same PID remains valid.
pub fn identify_agent_with_extra_excluding(
    system: &System,
    shell_pid: Pid,
    children_index: &ProcessChildrenIndex,
    extra_signatures: &[AgentSignature],
    excluded_launchers: &[AgentProcessKey],
) -> Option<AgentIdentity> {
    // Tracks the best match found so far as (is_interpreted, depth, pid)
    // plus its class -- the CLI process is closer to the pane shell than
    // its internal helper processes (for example Codex's code-mode host),
    // so lower depth (and, tie-broken, lower pid) wins among matches of the
    // same provenance, matching the old `min_by_key((depth, pid))`
    // semantics exactly.
    //
    // `is_interpreted` breaks that tie the other way for one specific
    // shape: some installs (e.g. Bun's global bin shim,
    // `node /home/.../bin/codex`) put a JS *launcher* directly on the
    // pane's shell -- matched only by unwrapping its argv (see
    // `identifying_process_names`), never by its own kernel name -- which
    // then spawns the real native CLI binary as a further child instead of
    // exec-replacing itself. That binary's kernel name matches the
    // signature directly and is the process actually holding the
    // transcript file open, so a same-signature *native* match found one
    // level past an interpreted one wins regardless of depth: the launcher
    // was never the CLI, just its spawner. The search only extends past an
    // interpreted match's own depth, never past a native one, so this
    // cannot turn into an unbounded deep search for an unrelated process
    // that happens to share a name.
    let mut best: Option<BestAgentMatch> = None;
    let mut queue: VecDeque<(Pid, usize)> = VecDeque::new();
    let mut visited: HashSet<Pid> = HashSet::new();
    queue.push_back((shell_pid, 0));
    visited.insert(shell_pid);

    while let Some((pid, depth)) = queue.pop_front() {
        if let Some(((best_is_interpreted, best_depth, _), _, _, _)) = &best {
            let search_limit = if *best_is_interpreted {
                best_depth + 1
            } else {
                *best_depth
            };
            if depth > search_limit {
                break;
            }
        }
        if let Some(process) = system.process(pid) {
            // Lowercased once per process, avoiding repeated allocation per
            // classification attempt. See `identifying_process_names` for why
            // more than the kernel name has to be considered. Candidate index
            // 0 is always the process's own kernel name (see that function);
            // anything matched further down the list was only inferred from
            // an interpreter's argv.
            let matched = identifying_process_names(process)
                .into_iter()
                .enumerate()
                .find_map(|(index, candidate)| {
                    match_process_name_with_extra(&candidate, extra_signatures).map(
                        |process_match| {
                            let is_interpreted =
                                index > 0 && !is_stale_name_native_invocation(process, &candidate);
                            (is_interpreted, candidate, process_match)
                        },
                    )
                });
            if let Some((is_interpreted, matched_name, process_match)) = matched {
                let process_key = AgentProcessKey {
                    class: process_match.class.clone(),
                    process_id: pid.as_u32(),
                    started_at_unix_seconds: process.start_time(),
                };
                let excluded = excluded_launchers.contains(&process_key)
                    && is_inferred_agent_launcher(process, &process_match.class, extra_signatures);
                if !excluded {
                    let key = (is_interpreted, depth, pid.as_u32());
                    let is_better = match &best {
                        None => true,
                        Some((existing_key, _, _, _)) => key < *existing_key,
                    };
                    if is_better {
                        best = Some((key, pid, matched_name, process_match));
                    }
                }
            }
        }
        for &child_pid in children_index.children_of(pid) {
            // A visited set guards against any (unexpected) cycle in a
            // stale/inconsistent snapshot -- process trees are finite in
            // practice, but nothing here depends on that being guaranteed.
            if visited.insert(child_pid) {
                queue.push_back((child_pid, depth + 1));
            }
        }
    }

    best.map(
        |((_, depth, _), pid, process_name, process_match)| AgentIdentity {
            pid: pid.as_u32(),
            started_at_unix_seconds: system.process(pid).map_or(0, sysinfo::Process::start_time),
            class: process_match.class,
            process_name,
            matched_signature: process_match.matched_signature,
            process_tree_depth: depth,
        },
    )
}

/// macOS only: whether `candidate` is the basename of a non-interpreter
/// `argv[0]`, i.e. a natively executed program rather than one handed to an
/// interpreter.
///
/// sysinfo keeps the kernel name it first read for the life of a macOS
/// process, so an agent first observed between `fork` and `exec` keeps the
/// parent's name (`bash`) and is recognised only through `argv[0]`. That match
/// is native evidence, not an interpreter-inferred one; ranking it as
/// interpreted would let a sibling launcher shim at a shallower depth win over
/// the real native process it spawned.
fn is_stale_name_native_invocation(process: &sysinfo::Process, candidate: &str) -> bool {
    cfg!(target_os = "macos")
        && argument_file_name(process.cmd(), 0)
            .is_some_and(|invoked| invoked == candidate && !is_interpreter_name(&invoked))
}

/// Whether this match is only a program handed to an interpreter, rather
/// than the current kernel name or invoked native executable. This also
/// preserves a native executable whose main thread changed its kernel name.
fn is_inferred_agent_launcher(
    process: &sysinfo::Process,
    class: &AgentClass,
    extra_signatures: &[AgentSignature],
) -> bool {
    if match_process_name_with_extra(
        &process.name().to_string_lossy().to_lowercase(),
        extra_signatures,
    )
    .is_some()
    {
        return false;
    }
    let arguments = process.cmd();
    if !argument_file_name(arguments, 0)
        .as_deref()
        .is_some_and(is_interpreter_name)
    {
        return false;
    }
    interpreted_program_name(arguments)
        .and_then(|name| match_process_name_with_extra(&name, extra_signatures))
        .is_some_and(|matched| &matched.class == class)
}

/// Capture same-provider inferred ancestors only while their selected child
/// exists in this supplied snapshot. Commit no partial chain outside the pane.
pub fn agent_launcher_ancestors(
    system: &System,
    pane_root: Pid,
    owner: &AgentIdentity,
    extra_signatures: &[AgentSignature],
) -> Vec<AgentProcessKey> {
    let owner_pid = Pid::from_u32(owner.pid);
    let Some(process) = system.process(owner_pid) else {
        return Vec::new();
    };
    if process.start_time() != owner.started_at_unix_seconds || owner_pid == pane_root {
        return Vec::new();
    }
    let mut next = process.parent();
    let mut visited = HashSet::from([owner_pid]);
    let mut ancestors = Vec::new();
    while let Some(pid) = next {
        if !visited.insert(pid) {
            return Vec::new();
        }
        let Some(parent) = system.process(pid) else {
            return Vec::new();
        };
        if is_inferred_agent_launcher(parent, &owner.class, extra_signatures) {
            ancestors.push(AgentProcessKey {
                class: owner.class.clone(),
                process_id: pid.as_u32(),
                started_at_unix_seconds: parent.start_time(),
            });
        }
        if pid == pane_root {
            return ancestors;
        }
        next = parent.parent();
    }
    Vec::new()
}

/// A complete refreshed process snapshot permits pruning ended or reused keys.
/// This does not infer an exit cause or change historical recovery ownership.
pub fn retain_current_agent_launchers(
    system: &System,
    launchers: &[AgentProcessKey],
) -> Vec<AgentProcessKey> {
    launchers
        .iter()
        .filter(|key| {
            system
                .process(Pid::from_u32(key.process_id))
                .is_some_and(|process| {
                    process.start_time() == key.started_at_unix_seconds
                        && process.exists()
                        && !matches!(
                            process.status(),
                            sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
                        )
                })
        })
        .cloned()
        .collect()
}

/// A process's arguments as the program itself would see them.
///
/// A pane runs its command through `$SHELL -c "<command line>"`. Linux replaces
/// the shell image on exec, so the process ends up reporting the program's own
/// tokenised argv. macOS keeps the wrapper's: the entire command line stays a
/// single argument, and nothing in it ever equals `--resume` or `--session-id`.
/// Anything scanning arguments for a flag therefore works on one platform and
/// silently finds nothing on the other.
///
/// Splitting on whitespace is deliberately simple. It is enough for the flags
/// this is used to find, and a path containing spaces would already be
/// ambiguous in a shell command line without quoting this cannot see.
pub fn effective_arguments(process: &sysinfo::Process) -> Vec<String> {
    let arguments: Vec<String> = process
        .cmd()
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    expand_shell_command_line(&arguments)
}

/// The pure half of [`effective_arguments`], so the expansion can be tested
/// without a live process.
fn expand_shell_command_line(arguments: &[String]) -> Vec<String> {
    let is_interpreter = arguments
        .first()
        .and_then(|argument| Path::new(argument).file_name())
        .is_some_and(|name| is_interpreter_name(&name.to_string_lossy().to_lowercase()));
    if !is_interpreter {
        return arguments.to_vec();
    }
    let Some(command_index) = arguments
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, argument)| !argument.starts_with('-'))
        .map(|(index, _)| index)
    else {
        return arguments.to_vec();
    };
    let mut expanded: Vec<String> = arguments[..command_index].to_vec();
    for argument in &arguments[command_index..] {
        expanded.extend(argument.split_whitespace().map(str::to_owned));
    }
    expanded
}

/// Every lowercase name a process may legitimately be recognised by, most
/// authoritative first.
///
/// The kernel's process name is normally right, but it is not portable for the
/// shape agent CLIs most often take. A CLI installed as a script with a shebang
/// -- `#!/usr/bin/env node`, or a shell wrapper -- is reported by Linux under
/// the script's own name, while macOS reports the *interpreter*: `node`, or
/// `sh`. Matching the kernel name alone therefore recognises the same installed
/// `claude` or `codex` on Linux and silently misses it on macOS.
///
/// The command line closes that gap. `argv[0]`'s file name is the path the
/// process was actually invoked as, and when that name is itself an
/// interpreter, the program it was handed (see `interpreted_program_name`,
/// which reduces `sh -c "vim codex.md"` to `vim` rather than to the whole
/// command line) is a candidate too -- that is the only thing left to
/// recognise a shebang-installed `claude` or `codex` by on macOS.
///
/// Both are strictly *fallback* candidates: the kernel name is returned first,
/// and the caller stops at the first candidate that matches, so an
/// interpreter-inferred name is only ever consulted when the kernel name
/// matched nothing. [`identify_agent_with_extra`] additionally treats such a
/// match as weaker evidence than a natively-named descendant, because the
/// launcher a shim runs is usually not the process actually doing the work.
pub fn identifying_process_names(process: &sysinfo::Process) -> Vec<String> {
    identifying_names(&process.name().to_string_lossy(), process.cmd())
}

/// [`identifying_process_names`] from a kernel name and argv read by other
/// means (the server's fresh identity guard reads them straight from the OS
/// rather than through a sysinfo `System`). Same candidates, same order.
pub fn identifying_names(kernel_name: &str, arguments: &[std::ffi::OsString]) -> Vec<String> {
    let invoked = argument_file_name(arguments, 0);
    // When the first argument is an interpreter, the program it was handed is
    // the name worth matching. Where that program sits is not fixed: a shebang
    // launch produces `["/bin/sh", "/path/codex"]`, while a shell running a
    // command line produces `["/bin/sh", "-c", "/path/codex"]`. Both occur --
    // Linux replaces the process name with the script's on exec, so the
    // distinction only becomes visible on macOS, where a pane's command stays
    // `sh -c ...` forever.
    let script = invoked
        .as_deref()
        .is_some_and(is_interpreter_name)
        .then(|| interpreted_program_name(arguments))
        .flatten();

    let mut candidates = vec![kernel_name.to_lowercase()];
    for candidate in [script, invoked].into_iter().flatten() {
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// The program handed to an interpreter. Shell-command evidence must describe
/// one literal invocation; an option operand is never a script identity.
fn interpreted_program_name(arguments: &[std::ffi::OsString]) -> Option<String> {
    let interpreter = argument_file_name(arguments, 0)?;
    let interpreter = interpreter.trim_end_matches(".exe");
    let is_shell = matches!(interpreter, "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish");
    let mut options = arguments.iter().skip(1);
    let mut command_operand = false;
    let mut program = None;
    while let Some(argument) = options.next() {
        let text = argument.to_string_lossy();
        if text == "--" {
            // Option parsing ends here, even if the script is named -c.
            program = options.next();
            break;
        }
        if !text.starts_with('-') || text == "-" {
            program = Some(argument);
            break;
        }
        if is_shell {
            if interpreter == "fish" && text == "--command" {
                command_operand = true;
                program = options.next();
                break;
            }
            // Support the actual pane -c launch, login/interactive variants,
            // and their combined flags. Other options may consume operands
            // (e.g. bash --rcfile/-o): refuse inference rather than label the
            // operand as an agent. This is not a general shell option parser.
            if text.starts_with("--")
                || !text[1..]
                    .chars()
                    .all(|flag| matches!(flag, 'c' | 'i' | 'l'))
            {
                return None;
            }
            if text[1..].contains('c') {
                command_operand = true;
                program = options.next();
                break;
            }
            continue;
        }
        if interpreter == "env" && matches!(text.as_ref(), "-S" | "--split-string") {
            command_operand = true;
            program = options.next();
            break;
        }
        if matches!(
            text.as_ref(),
            "-c" | "-e" | "--eval" | "--print" | "-p" | "-m"
        ) {
            return None;
        }
    }
    let program = program?;
    if command_operand {
        literal_single_command_program(&program.to_string_lossy())
    } else {
        std::path::Path::new(program)
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
    }
}

/// Conservative identity parser, not a shell execution or expansion engine.
/// Validate the whole command even though only its first word is returned.
fn literal_single_command_program(command: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut quote = Quote::None;
    let mut characters = command.chars();
    let mut word = String::new();
    let mut in_word = false;
    let mut program = None;
    while let Some(character) = characters.next() {
        if character == '\0' {
            return None;
        }
        match quote {
            Quote::Single => {
                if character == '\'' {
                    quote = Quote::None;
                } else {
                    word.push(character);
                }
            }
            Quote::Double => match character {
                '"' => quote = Quote::None,
                '$' | '`' => return None,
                '\\' => {
                    let escaped = characters.next()?;
                    if matches!(escaped, '\0' | '\n' | '\r') {
                        return None;
                    }
                    if !matches!(escaped, '$' | '`' | '"' | '\\') {
                        word.push('\\');
                    }
                    word.push(escaped);
                }
                _ => word.push(character),
            },
            Quote::None => match character {
                '\'' => {
                    quote = Quote::Single;
                    in_word = true;
                }
                '"' => {
                    quote = Quote::Double;
                    in_word = true;
                }
                '\\' => {
                    let escaped = characters.next()?;
                    if matches!(escaped, '\0' | '\n' | '\r') {
                        return None;
                    }
                    word.push(escaped);
                    in_word = true;
                }
                ' ' | '\t' => {
                    if in_word && program.is_none() {
                        program = Some(std::mem::take(&mut word));
                    }
                    word.clear();
                    in_word = false;
                }
                ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '\n' | '\r' | '$' | '`'
                | '*' | '?' | '[' | ']' | '~' => return None,
                '#' if !in_word => return None,
                _ => {
                    word.push(character);
                    in_word = true;
                }
            },
        }
    }
    if !matches!(quote, Quote::None) {
        return None;
    }
    if in_word && program.is_none() {
        program = Some(word);
    }
    let program = program?;
    std::path::Path::new(&program)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
}

/// File name of the argument at `index`, lowercased.
fn argument_file_name(arguments: &[std::ffi::OsString], index: usize) -> Option<String> {
    let argument = arguments.get(index)?;
    Path::new(argument)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
}

/// Whether a program merely *runs* another program named after it.
///
/// Deliberately a closed list. Consulting the second argument for any process
/// would misread `vim codex.md` as the agent itself; consulting it only behind
/// a known interpreter keeps the rule to the case it exists for, and leaves
/// `sh -c "codex …"` alone because that command's second argument is `-c`.
fn is_interpreter_name(name: &str) -> bool {
    const INTERPRETERS: &[&str] = &[
        "sh", "bash", "dash", "zsh", "ksh", "fish", "env", "node", "nodejs", "deno", "bun",
        "python", "python3", "ruby", "perl",
    ];
    INTERPRETERS.contains(&name) || INTERPRETERS.contains(&name.trim_end_matches(".exe"))
}

/// Classifies a single (already-lowercased) process name against the shared
/// first-party provider registry, generic built-ins, then `extra_signatures`.
/// That order lets configuration add coverage without silently shadowing an
/// agent whose launch/resume semantics ilium already knows.
#[cfg(test)]
fn classify_process_name_with_extra(
    lowercase_name: &str,
    extra_signatures: &[AgentSignature],
) -> Option<AgentClass> {
    match_process_name_with_extra(lowercase_name, extra_signatures).map(|matched| matched.class)
}

/// Matches one process while retaining which registry signature justified the
/// class. Built-ins keep priority over generic/custom entries so configuration
/// cannot shadow first-party provider behavior.
fn match_process_name_with_extra(
    lowercase_name: &str,
    extra_signatures: &[AgentSignature],
) -> Option<AgentProcessMatch> {
    if let Some((provider, signature)) =
        BuiltinAgentProvider::ALL.into_iter().find_map(|provider| {
            provider
                .process_name_substrings()
                .iter()
                .find(|substring| lowercase_name.contains(**substring))
                .map(|signature| (provider, *signature))
        })
    {
        return Some(AgentProcessMatch {
            class: provider.class(),
            matched_signature: signature.to_string(),
        });
    }

    GENERIC_AGENT_SIGNATURES
        .iter()
        .chain(extra_signatures)
        .find(|signature| lowercase_name.contains(signature.name_substring.as_ref()))
        .map(|signature| AgentProcessMatch {
            class: (signature.class_of)(lowercase_name),
            matched_signature: signature.name_substring.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name/argv core yields the kernel name first, then the program an
    /// interpreter runs, then the invoked file name, without duplicates.
    #[test]
    fn identifying_names_from_raw_facts_match_the_sysinfo_candidates() {
        let arguments = |values: &[&str]| -> Vec<std::ffi::OsString> {
            values.iter().map(std::ffi::OsString::from).collect()
        };
        assert_eq!(
            identifying_names("Codex", &arguments(&["/usr/bin/codex", "--yolo"])),
            vec!["codex".to_owned()]
        );
        assert_eq!(
            identifying_names("node", &arguments(&["node", "/home/u/.bun/bin/claude"])),
            vec!["node".to_owned(), "claude".to_owned()]
        );
        assert_eq!(
            identifying_names("sh", &arguments(&["/bin/sh", "-c", "/opt/codex"])),
            vec!["sh".to_owned(), "codex".to_owned()]
        );
        assert_eq!(identifying_names("bash", &[]), vec!["bash".to_owned()]);
    }

    /// A scoped refresh must cover every descendant of each pane root, the
    /// roots themselves, and nothing outside those trees.
    #[test]
    fn process_subtree_covers_descendants_of_every_root_only() {
        let pid = Pid::from_u32;
        let mut edges: HashMap<Pid, Vec<Pid>> = HashMap::new();
        edges.insert(pid(10), vec![pid(11), pid(12)]);
        edges.insert(pid(12), vec![pid(13)]);
        edges.insert(pid(20), vec![pid(21)]);
        edges.insert(pid(1), vec![pid(10), pid(20), pid(30)]);
        let index = ProcessChildrenIndex(edges);

        assert_eq!(
            process_subtree(&index, &[pid(10), pid(20), pid(10)]),
            vec![pid(10), pid(11), pid(12), pid(13), pid(20), pid(21)]
        );
        assert_eq!(process_subtree(&index, &[pid(99)]), vec![pid(99)]);
        assert!(process_subtree(&index, &[]).is_empty());
    }

    /// The shebang case this exists for: the kernel puts the interpreter in
    /// the first argument and the agent's own script in the second, so the
    /// script is the name that must be reachable.
    #[test]
    fn an_interpreter_hands_its_script_name_on() {
        assert!(is_interpreter_name("sh"));
        assert!(is_interpreter_name("node"));
        assert!(is_interpreter_name("python3"));
        // Windows spells the same interpreters with an extension.
        assert!(is_interpreter_name("node.exe"));
    }

    /// The list is closed on purpose: consulting a second argument for any
    /// process at all would read `vim codex.md` as the agent itself.
    #[test]
    fn an_ordinary_program_is_not_treated_as_an_interpreter() {
        assert!(!is_interpreter_name("vim"));
        assert!(!is_interpreter_name("codex"));
        assert!(!is_interpreter_name("claude"));
        assert!(!is_interpreter_name(""));
    }

    /// Both shapes a real pane produces. A shebang launch puts the script
    /// straight after the interpreter; a shell running a command line puts it
    /// after `-c`, which is what macOS keeps reporting for a live pane.
    #[test]
    fn an_interpreter_is_followed_to_its_program_whichever_shape_it_takes() {
        let shebang = [
            std::ffi::OsString::from("/bin/sh"),
            std::ffi::OsString::from("/tmp/fixtures/codex"),
        ];
        let command_line = [
            std::ffi::OsString::from("/bin/sh"),
            std::ffi::OsString::from("-c"),
            std::ffi::OsString::from("/tmp/fixtures/codex"),
        ];

        assert_eq!(interpreted_program_name(&shebang).as_deref(), Some("codex"));
        assert_eq!(
            interpreted_program_name(&command_line).as_deref(),
            Some("codex")
        );
    }

    /// `sh -c` receives a whole command line as one argument, so the program is
    /// its first token. Without that, `vim codex.md` reads as a program whose
    /// name contains `codex`, and a substring registry would call it the agent.
    #[test]
    fn a_command_line_is_reduced_to_the_program_it_runs() {
        let editing_a_file = [
            std::ffi::OsString::from("/bin/sh"),
            std::ffi::OsString::from("-c"),
            std::ffi::OsString::from("vim codex.md"),
        ];

        assert_eq!(
            interpreted_program_name(&editing_a_file).as_deref(),
            Some("vim"),
            "the program is the first token, not the whole command line"
        );
        assert!(
            classify_process_name_with_extra("vim", &[]).is_none(),
            "editing a file named after an agent must not look like the agent"
        );
    }

    #[test]
    fn compound_shell_commands_cannot_revive_a_stopped_agent() {
        for command in [
            "codex; printf returned",
            "'/tmp/fixtures/codex' --resume session; sleep 1",
            "claude && printf returned",
            "codex || printf returned",
            "codex | cat",
            "codex & wait",
            "codex\nprintf returned",
            "codex > output",
            "codex $(printf argument)",
            "codex `printf argument`",
        ] {
            let arguments = [
                std::ffi::OsString::from("/bin/sh"),
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from(command),
            ];
            assert_eq!(
                interpreted_program_name(&arguments),
                None,
                "a compound or dynamic shell command cannot prove a live agent: {command}"
            );
        }
    }

    #[test]
    fn single_shell_commands_keep_literal_quoted_agent_identity() {
        for (command, expected) in [
            ("'/tmp/fixtures/codex' --resume session", "codex"),
            (
                "\"/tmp/fixture directory/claude\" --resume session",
                "claude",
            ),
            ("codex --prompt 'literal ; | & > text'", "codex"),
            ("claude --prompt \"literal ; | & > text\"", "claude"),
        ] {
            let arguments = [
                std::ffi::OsString::from("/bin/sh"),
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from(command),
            ];
            assert_eq!(
                interpreted_program_name(&arguments).as_deref(),
                Some(expected),
                "literal quotes must not invalidate a single agent invocation: {command}"
            );
        }
    }

    // Add to the existing ilium-detect test module, beside main's two RED tests.
    #[test]
    fn literal_shell_identity_rejects_malformed_or_dynamic_operands() {
        for command in [
            "codex '",
            "codex \"",
            "codex \\",
            "'codex' \\",
            "codex \\\nargument",
            "codex \\\rargument",
            "codex $(echo x)",
            "codex \"$(echo x)\"",
            "codex `echo x`",
            "codex \"`echo x`\"",
            "codex ${dynamic}",
            "codex # comment",
            "codex;",
            "codex &&",
            "codex\0",
        ] {
            assert_eq!(literal_single_command_program(command), None, "{command:?}");
        }
        for command in [
            "codex --prompt escaped\\;literal",
            "codex --prompt escaped\\|literal",
            "codex --prompt 'literal $(data) `data`'",
            "  'co'dex --prompt \"literal \\\"quoted\\\" data\"  ",
        ] {
            assert_eq!(
                literal_single_command_program(command).as_deref(),
                Some("codex"),
                "{command:?}"
            );
        }
    }

    #[test]
    fn shell_command_mode_is_specific_to_shells_and_combined_c_flags() {
        for shell in ["/bin/sh", "/bin/bash", "/bin/zsh", "sh.exe"] {
            let simple = [
                shell.into(),
                "-lc".into(),
                "'/tmp/fixtures/codex' -c code_mode".into(),
            ];
            assert_eq!(interpreted_program_name(&simple).as_deref(), Some("codex"));
            let compound = [shell.into(), "-lc".into(), "codex; printf returned".into()];
            assert_eq!(interpreted_program_name(&compound), None);
        }
        for interpreter in ["python3", "node", "bun"] {
            let code = [
                interpreter.into(),
                "-c".into(),
                "codex; unrelated_code".into(),
            ];
            assert_eq!(interpreted_program_name(&code), None);
        }
    }

    #[test]
    fn literal_script_operands_preserve_interpreter_and_agent_configuration_arguments() {
        for interpreter in ["sh", "node", "bun", "env"] {
            let script = [
                interpreter.into(),
                "/tmp/fixture directory/codex".into(),
                "-c".into(),
                "code_mode=enabled".into(),
            ];
            assert_eq!(interpreted_program_name(&script).as_deref(), Some("codex"));
        }
        let split_env = [
            "env".into(),
            "-S".into(),
            "'/tmp/fixture directory/codex' -c code_mode".into(),
        ];
        assert_eq!(
            interpreted_program_name(&split_env).as_deref(),
            Some("codex")
        );
    }

    /// The shape macOS reports for a pane: the shell keeps its own argv and
    /// the program's whole command line stays one argument, so a flag scan
    /// finds nothing until it is expanded.
    #[test]
    fn a_shell_wrapped_command_line_expands_into_the_tokens_the_program_sees() {
        let wrapped = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "/tmp/claude --resume abc123 /tmp/session.jsonl".to_string(),
        ];

        let expanded = expand_shell_command_line(&wrapped);

        assert_eq!(
            expanded,
            vec![
                "/bin/sh",
                "-c",
                "/tmp/claude",
                "--resume",
                "abc123",
                "/tmp/session.jsonl"
            ]
        );
    }

    /// A program that is not an interpreter already reports its own argv, and
    /// splitting it again would corrupt an argument that legitimately contains
    /// a space.
    #[test]
    fn a_direct_invocation_is_left_alone() {
        let direct = [
            "/tmp/claude".to_string(),
            "--resume".to_string(),
            "abc 123".to_string(),
        ];

        assert_eq!(expand_shell_command_line(&direct), direct.to_vec());
    }

    #[test]
    fn an_argument_is_reduced_to_its_lowercase_file_name() {
        let arguments = [
            std::ffi::OsString::from("/bin/sh"),
            std::ffi::OsString::from("/Tmp/Fixtures/Codex"),
        ];

        assert_eq!(argument_file_name(&arguments, 0).as_deref(), Some("sh"));
        assert_eq!(argument_file_name(&arguments, 1).as_deref(), Some("codex"));
        // Past the end is "unknown", not a panic: a process can be inspected
        // while its argument vector is still being read.
        assert_eq!(argument_file_name(&arguments, 2), None);
    }

    /// Loads a captured screen-text fixture from `tests/fixtures/`.
    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("failed to read fixture {path}: {error}");
        })
    }

    fn dimmed_ascii_cells(row: u16, start_column: u16, text: &str) -> Vec<(u16, u16)> {
        (0..text.len())
            .map(|offset| {
                (
                    row,
                    start_column.saturating_add(u16::try_from(offset).expect("short fixture")),
                )
            })
            .collect()
    }

    #[test]
    fn claude_code_mid_turn_is_working() {
        assert_eq!(
            classify_activity(&fixture("claude_code_working.txt")),
            AgentTurn::Working
        );
    }

    #[test]
    fn claude_code_idle_prompt_is_idle() {
        assert_eq!(
            classify_activity(&fixture("claude_code_idle.txt")),
            AgentTurn::Idle
        );
    }

    #[test]
    fn claude_idle_truncated_custom_footer_is_not_live_activity() {
        // Captured read-only from a completed live Claude pane, 2026-10-17;
        // account information is redacted in the fixture.
        let screen = fixture("claude_idle_truncated_custom_footer.txt");
        let classification = classify_activity_for_agent_detailed(&AgentClass::Claude, &screen);
        assert_eq!(classification.turn, AgentTurn::Idle);
        assert_eq!(classification.evidence, ActivityEvidence::NoActiveMarker);
        assert_eq!(classification.matched_line, None);
        assert_eq!(classify_activity(&screen), AgentTurn::Idle);
    }

    #[test]
    fn claude_live_status_requires_terminal_chrome() {
        for line in [
            "Session: shared observation (first seen 4m …",
            "The operation took 6s … and is complete.",
            "● The operation… (6s) finished successfully.",
            "✻ The operation took 6s … and is complete.",
            "✻ Thinking… yesterday took 6s",
        ] {
            assert_eq!(
                classify_activity_for_agent(&AgentClass::Claude, line),
                AgentTurn::Idle,
                "{line}"
            );
        }
    }

    #[test]
    fn claude_custom_footer_cannot_supply_live_activity_chrome() {
        let screen =
            "✻ Cogitated for 29s · done 8:27 AM\n────────\n❯\n────────\n✻ Observing… (4m)\n";
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, screen),
            AgentTurn::Idle
        );
    }

    #[test]
    fn claude_spinner_frames_preserve_live_status_after_summary() {
        for spinner in ['·', '✢', '✳', '∗', '✻', '✽'] {
            let live_line =
                format!("{spinner} Moonwalking… (running stop hooks… 1/2 · 6s · ↓ 4 tokens)");
            let screen = format!("✻ Cogitated for 29s · done 8:27 AM\n{live_line}\n❯");
            let classification = classify_activity_for_agent_detailed(&AgentClass::Claude, &screen);
            assert_eq!(classification.turn, AgentTurn::Working);
            assert_eq!(classification.evidence, ActivityEvidence::ClaudeLiveStatus);
            assert_eq!(
                classification.matched_line.as_deref(),
                Some(live_line.as_str())
            );
        }
    }

    #[test]
    fn claude_ascii_and_six_point_spinner_frames_keep_active_turn_working() {
        for spinner in ['✶', '*'] {
            let screen = format!(
                "● Reading 1 file…\n  ⎿ questions/q12.txt\n\n{spinner} Considering… (51s · ↓ 3.5k tokens)\n\n────────────\n❯\n────────────\n  ⏵⏵ accept edits on (shift+tab to cycle)"
            );
            assert_eq!(
                classify_activity_for_agent(&AgentClass::Claude, &screen),
                AgentTurn::Working,
                "live Claude spinner frame {spinner:?} must not report idle"
            );
        }
    }

    /// Pane rows of a real Claude Haiku turn captured mid-run with a queued
    /// message: the live status line carries the six-point `✶` frame, and the
    /// composer below shows the queue hint instead of an empty prompt.
    #[test]
    fn real_claude_capture_with_six_point_spinner_and_queued_input_is_working() {
        assert_eq!(
            classify_activity_for_agent(
                &AgentClass::Claude,
                &fixture("claude_working_six_point_spinner_with_queued_input.txt")
            ),
            AgentTurn::Working
        );
    }

    #[test]
    fn claude_ascii_bullet_in_transcript_is_not_live_spinner() {
        let screen = "* Considering… (51s · example)\n\nFinal answer.\n\n────────────\n❯\n────────────\n  ⏵⏵ accept edits on (shift+tab to cycle)";
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, screen),
            AgentTurn::Idle
        );
    }

    #[test]
    fn claude_code_awaiting_approval_is_waiting_approval() {
        assert_eq!(
            classify_activity(&fixture("claude_code_awaiting_approval.txt")),
            AgentTurn::WaitingApproval
        );
    }

    #[test]
    fn claude_ask_user_question_with_goal_history_is_waiting_approval() {
        let screen = fixture("claude_ask_user_question_with_goal_history.txt");
        assert_eq!(classify_activity(&screen), AgentTurn::WaitingApproval);
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, &screen),
            AgentTurn::WaitingApproval
        );
    }

    #[test]
    fn question_dialog_outranks_stale_working_marker() {
        let stale = format!(
            "✻ Herding… (3m 2s · esc to interrupt)\n{}",
            fixture("claude_ask_user_question_with_goal_history.txt")
        );
        assert_eq!(classify_activity(&stale), AgentTurn::WaitingApproval);
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, &stale),
            AgentTurn::WaitingApproval
        );
    }

    #[test]
    fn quoted_question_dialog_above_live_work_stays_working() {
        let quoted = format!(
            "{}\n✻ Herding… (3m 2s · esc to interrupt)\n",
            fixture("claude_ask_user_question_with_goal_history.txt")
        );
        assert_eq!(classify_activity(&quoted), AgentTurn::Working);
    }

    #[test]
    fn claude_code_resume_full_session_prompt_yields_key_2() {
        assert_eq!(
            interstitial_prompt_response(
                &AgentClass::Claude,
                &fixture("claude_code_resume_full_session_prompt.txt")
            ),
            Some("2")
        );
    }

    #[test]
    fn resume_prompt_wording_quoted_in_transcript_does_not_match() {
        assert_eq!(
            interstitial_prompt_response(
                &AgentClass::Claude,
                &fixture("claude_code_resume_prompt_quoted_in_transcript.txt")
            ),
            None
        );
    }

    #[test]
    fn resume_prompt_does_not_match_for_codex() {
        assert_eq!(
            interstitial_prompt_response(
                &AgentClass::Codex,
                &fixture("claude_code_resume_full_session_prompt.txt")
            ),
            None
        );
    }

    #[test]
    fn plain_shell_has_no_interstitial_prompt() {
        assert_eq!(
            interstitial_prompt_response(&AgentClass::Claude, &fixture("plain_shell.txt")),
            None
        );
    }

    #[test]
    fn completed_goal_does_not_wait_on_historical_background_agent() {
        let screen = fixture("claude_completed_goal_after_background_wait.txt");
        assert_eq!(classify_activity(&screen), AgentTurn::Idle);
        let classified = classify_activity_for_agent_detailed(&AgentClass::Claude, &screen);
        assert_eq!(classified.turn, AgentTurn::Idle);
        assert_ne!(classified.evidence, ActivityEvidence::BackgroundWait);
    }

    #[test]
    fn new_background_wait_after_completed_turn_remains_waiting() {
        let screen = "✻ Cooked for 12s · done 4:57 PM\n✻ Waiting for 1 background agent to finish";
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, screen),
            AgentTurn::WaitingSubagents
        );
    }

    #[test]
    fn latest_completed_turn_supersedes_historical_running_suffix() {
        let screen = "✻ Cooked for 12s · 1 shell still running\n● Shell finished\n✻ Cooked for 3s · done 5:00 PM";
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, screen),
            AgentTurn::Idle
        );
    }

    #[test]
    fn background_wait_in_explanatory_prose_is_not_live_status() {
        let screen =
            "The detector says waiting for background agents when it sees this sentence.\n❯";
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, screen),
            AgentTurn::Idle
        );
    }

    #[test]
    fn claude_code_waiting_on_background_agents_is_waiting_background() {
        assert_eq!(
            classify_activity(&fixture("claude_code_waiting_background.txt")),
            AgentTurn::WaitingSubagents
        );
    }

    #[test]
    fn claude_code_waiting_on_dynamic_workflow_is_waiting_subagents() {
        let fixture_text = fixture("claude_code_waiting_dynamic_workflow.txt");
        assert_eq!(
            classify_activity(&fixture_text),
            AgentTurn::WaitingSubagents
        );
        let classified = classify_activity_for_agent_detailed(&AgentClass::Claude, &fixture_text);
        assert_eq!(classified.turn, AgentTurn::WaitingSubagents);
        assert_eq!(classified.evidence, ActivityEvidence::BackgroundWait);
    }

    #[test]
    fn workflow_mentioned_in_prose_is_not_a_wait() {
        for screen in [
            "I will start a dynamic workflow soon.\n❯",
            "Waiting for the workflow design review.\n❯",
        ] {
            assert_eq!(
                classify_activity_for_agent(&AgentClass::Claude, screen),
                AgentTurn::Idle,
                "{screen}"
            );
        }
    }

    #[test]
    fn claude_code_completed_turn_with_shell_still_running_is_background_task_still_running() {
        let fixture_text = fixture("claude_code_shell_still_running.txt");
        assert_eq!(classify_activity(&fixture_text), AgentTurn::Settling);
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, &fixture_text),
            AgentTurn::Settling
        );
    }

    #[test]
    fn claude_code_completed_turn_with_monitor_still_running_is_background_task_still_running() {
        let fixture_text = fixture("claude_code_monitor_still_running.txt");
        assert_eq!(classify_activity(&fixture_text), AgentTurn::Settling);
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, &fixture_text),
            AgentTurn::Settling
        );
    }

    #[test]
    fn prose_mentioning_shell_or_running_alone_is_idle_not_waiting_background() {
        assert_eq!(
            classify_activity("I opened a new shell for the migration."),
            AgentTurn::Idle
        );
        assert_eq!(
            classify_activity("The dev server is running now."),
            AgentTurn::Idle
        );
    }

    #[test]
    fn codex_mid_turn_is_working() {
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Codex, &fixture("codex_working.txt"),),
            AgentTurn::Working
        );
    }

    #[test]
    fn codex_working_status_behind_a_leading_glyph_is_working() {
        // Real captured Codex chrome (see
        // `codex_goal_active_wide_footer.txt`) prefixes the activity word
        // with a bullet instead of putting it at column 0. Strip the
        // "esc to interrupt" hint that fixture also carries so this
        // exercises `looks_like_codex_live_status_line` itself rather than
        // being short-circuited by the interrupt-marker check.
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Codex, "• Working… (5m)"),
            AgentTurn::Working
        );
    }

    /// The activity word can legitimately appear earlier on the same line as
    /// ordinary prose (no segment boundary) and again as the real status
    /// segment. Every occurrence must be boundary-checked -- stopping at the
    /// first (prose) occurrence would misreport a live turn as idle.
    #[test]
    fn codex_status_segment_after_a_prose_occurrence_of_the_same_word_is_working() {
        assert_eq!(
            classify_activity_for_agent(
                &AgentClass::Codex,
                "tests are running fine · Running… (5m)"
            ),
            AgentTurn::Working
        );
    }

    #[test]
    fn codex_activity_word_embedded_in_a_longer_word_is_not_working() {
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Codex, "Regenerating… (5m) is not a status"),
            AgentTurn::Idle
        );
    }

    #[test]
    fn codex_completed_timing_summary_is_idle() {
        assert_eq!(
            classify_activity_for_agent(
                &AgentClass::Codex,
                "Implemented the requested change… 12s\n\nSend a message",
            ),
            AgentTurn::Idle
        );
    }

    #[test]
    fn codex_idle_prompt_is_idle() {
        assert_eq!(
            classify_activity(&fixture("codex_idle.txt")),
            AgentTurn::Idle
        );
    }

    #[test]
    fn codex_awaiting_approval_is_waiting_approval() {
        assert_eq!(
            classify_activity(&fixture("codex_awaiting_approval.txt")),
            AgentTurn::WaitingApproval
        );
    }

    #[test]
    fn codex_folder_trust_modal_never_receives_initial_input() {
        // Captured from codex-cli 0.157.1 in a fresh temporary directory.
        let screen = fixture("codex_trust_folder.txt");
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Codex, &screen),
            AgentTurn::WaitingApproval
        );
        assert!(!is_agent_prompt_ready(&AgentClass::Codex, &screen));
    }

    #[test]
    fn claude_folder_trust_modal_never_receives_initial_input() {
        // Captured from a live Claude Code 2.1.283 PTY in a fresh temporary
        // folder with one project-local permission rule; no trust was granted.
        let screen = fixture("claude_folder_trust.txt");
        let classification = classify_activity_for_agent_detailed(&AgentClass::Claude, &screen);
        assert_eq!(classification.turn, AgentTurn::WaitingApproval);
        assert_eq!(classification.evidence, ActivityEvidence::FolderTrustPrompt);
        assert!(!is_agent_prompt_ready(&AgentClass::Claude, &screen));
        assert_eq!(
            classify_activity_for_agent(&AgentClass::Claude, "Yes, I trust this folder"),
            AgentTurn::Idle
        );
    }

    #[test]
    fn prose_mentioning_yes_and_no_is_idle_not_waiting_approval() {
        assert_eq!(
            classify_activity(&fixture("claude_code_prose_with_yes_no.txt")),
            AgentTurn::Idle
        );
    }

    #[test]
    fn prose_mentioning_background_or_waiting_alone_is_idle_not_waiting_background() {
        assert_eq!(
            classify_activity("I'll run this in the background and keep waiting for input."),
            AgentTurn::Idle
        );
        assert_eq!(
            classify_activity("Waiting for the build to finish."),
            AgentTurn::Idle
        );
    }

    #[test]
    fn rhetorical_question_with_not_is_not_waiting_approval() {
        assert_eq!(
            classify_activity("Does that make sense, or not?"),
            AgentTurn::Idle
        );
    }

    #[test]
    fn question_with_yes_no_as_substrings_of_other_words_is_not_waiting_approval() {
        // "yesterday" contains " yes" and "nothing" contains " no" as raw
        // substrings -- confirms the whole-word tokenizer in
        // `looks_like_confirmation_prompt` doesn't false-positive on them.
        assert_eq!(
            classify_activity("Did yesterday's changes land, or is there nothing new?"),
            AgentTurn::Idle
        );
    }

    #[test]
    fn numbered_analysis_with_stray_cursor_elsewhere_is_idle() {
        assert_eq!(
            classify_activity(&fixture(
                "claude_code_numbered_analysis_with_stray_cursor.txt"
            )),
            AgentTurn::Idle
        );
    }

    #[test]
    fn rename_plan_confirmation_menu_is_waiting_approval() {
        assert_eq!(
            classify_activity(&fixture("claude_code_rename_confirm_prompt.txt")),
            AgentTurn::WaitingApproval
        );
    }

    #[test]
    fn plain_shell_prompt_has_no_activity_signal() {
        assert_eq!(
            classify_activity(&fixture("plain_shell.txt")),
            AgentTurn::Idle
        );
    }

    #[test]
    fn fresh_screen_detection_covers_all_builtin_agents_without_treating_idle_as_fresh() {
        for class in [
            AgentClass::Claude,
            AgentClass::Codex,
            AgentClass::Antigravity,
        ] {
            assert!(is_fresh_agent_screen(
                &class,
                "Conversation cleared\n\nStart a new task"
            ));
        }
        assert!(is_fresh_agent_screen(
            &AgentClass::Codex,
            &fixture("codex_idle.txt")
        ));
        assert!(!is_fresh_agent_screen(
            &AgentClass::Claude,
            &fixture("claude_code_idle.txt")
        ));
        assert!(!is_fresh_agent_screen(
            &AgentClass::Antigravity,
            "Finished the requested task\nType a message"
        ));
    }

    #[test]
    fn prompt_readiness_requires_each_provider_visible_composer() {
        assert!(is_agent_prompt_ready(
            &AgentClass::Codex,
            &fixture("codex_idle.txt")
        ));
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &fixture("codex_dynamic_placeholder_idle.txt"),
            10,
            2,
            &dimmed_ascii_cells(10, 2, "Explain this codebase"),
        ));
        assert!(is_agent_prompt_ready(
            &AgentClass::Claude,
            &fixture("claude_code_idle.txt")
        ));
        assert!(is_agent_prompt_ready(
            &AgentClass::Antigravity,
            "Welcome to Antigravity\nType a message"
        ));
        assert!(!is_agent_prompt_ready(
            &AgentClass::Codex,
            &fixture("codex_awaiting_approval.txt")
        ));
        assert!(!is_agent_prompt_ready(
            &AgentClass::Claude,
            &fixture("claude_code_awaiting_approval.txt")
        ));
        assert!(!is_agent_prompt_ready(
            &AgentClass::Other("opencode".to_owned()),
            "Type a message"
        ));
    }

    #[test]
    fn antigravity_prompt_readiness_requires_the_empty_composer_cursor() {
        let empty_composer = "Welcome to Antigravity\n>\n";
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            empty_composer,
            1,
            2,
            &[],
        ));
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            "Welcome to Antigravity\n  >\n",
            1,
            4,
            &[],
        ));

        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            "> draft text\n",
            0,
            12,
            &[],
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            "> draft text\n",
            0,
            2,
            &[],
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            empty_composer,
            0,
            1,
            &[],
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            empty_composer,
            1,
            3,
            &[],
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Antigravity,
            "Welcome to Antigravity\n>\nEnter to select · Esc to cancel\n",
            1,
            2,
            &[],
        ));
    }

    #[test]
    fn codex_composer_hint_under_a_live_modal_is_not_prompt_ready() {
        // Codex can keep its composer hint rendered on screen underneath an
        // approval dialog or other modal; prompt-readiness must gate on the
        // shared activity classification too, not just the composer marker,
        // or a one-shot initial prompt gets injected into the modal instead.
        let screen = "Allow this command?\n❯ 1. Yes\n  2. No\n\nSend a message";
        assert!(!is_agent_prompt_ready(&AgentClass::Codex, screen));
    }

    #[test]
    fn codex_numbered_choice_cursor_is_not_a_free_form_composer() {
        let screen = "Select a mode\n› 1. Read only\n  2. Full access";
        assert!(!is_agent_prompt_ready(&AgentClass::Codex, screen));
    }

    #[test]
    fn codex_dirty_composer_is_not_prompt_ready() {
        let screen = fixture("codex_dirty_composer.txt");
        let draft_column = screen
            .lines()
            .nth(2)
            .expect("dirty composer row")
            .chars()
            .count();
        assert!(!is_agent_prompt_ready(&AgentClass::Codex, &screen));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &screen,
            2,
            draft_column.try_into().expect("draft column fits in u16"),
            &[],
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &screen,
            2,
            2,
            &[],
        ));
    }

    #[test]
    fn codex_cursor_aware_readiness_requires_the_first_input_cell() {
        let placeholder_screen = fixture("codex_dynamic_placeholder_idle.txt");
        assert!(!is_agent_prompt_ready(
            &AgentClass::Codex,
            &placeholder_screen
        ));
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &placeholder_screen,
            10,
            2,
            &dimmed_ascii_cells(10, 2, "Explain this codebase"),
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &placeholder_screen,
            10,
            8,
            &dimmed_ascii_cells(10, 2, "Explain this codebase"),
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &placeholder_screen,
            9,
            2,
            &dimmed_ascii_cells(10, 2, "Explain this codebase"),
        ));

        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            "  › rotating placeholder\nReady",
            0,
            4,
            &dimmed_ascii_cells(0, 4, "rotating placeholder"),
        ));
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            "›\nReady",
            0,
            1,
            &[],
        ));
        assert!(is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            &fixture("codex_goal_achieved_wide_footer.txt"),
            2,
            2,
            &dimmed_ascii_cells(2, 2, "Send a message"),
        ));
        assert!(!is_agent_prompt_ready_at_cursor(
            &AgentClass::Codex,
            "Select a mode\n› 1. Read only\n  2. Full access",
            1,
            2,
            &dimmed_ascii_cells(1, 2, "1. Read only"),
        ));
    }

    #[test]
    fn legacy_codex_box_must_be_visibly_empty() {
        assert!(is_agent_prompt_ready(
            &AgentClass::Codex,
            &fixture("codex_idle.txt")
        ));
        assert!(!is_agent_prompt_ready(
            &AgentClass::Codex,
            "╭────╮\n│draft│\n╰────╯\nSend a message"
        ));
    }

    /// Codex marks the highlighted entry of its numbered modals with `›`, not
    /// with Claude Code's `❯`. Recognizing only the latter left that whole
    /// family of dialogs classified `Idle` -- the sidebar never reported the
    /// agent as blocked on the user -- unless a footer hint happened to be
    /// visible too.
    #[test]
    fn a_numbered_modal_using_codex_own_cursor_glyph_is_waiting_approval() {
        let screen = "Select a mode\n› 1. Read only\n  2. Full access";

        assert_eq!(
            classify_activity_for_agent(&AgentClass::Codex, screen),
            AgentTurn::WaitingApproval
        );
        assert_eq!(classify_activity(screen), AgentTurn::WaitingApproval);
        assert_eq!(
            classify_activity_for_agent_detailed(&AgentClass::Codex, screen)
                .matched_line
                .as_deref(),
            Some("› 1. Read only"),
            "the evidence line must be the cursor-marked option the rule matched"
        );
    }

    /// The same glyph opens Codex's free-form composer, where it introduces a
    /// rotating placeholder rather than a menu entry. An idle composer must
    /// stay idle.
    #[test]
    fn codex_composer_placeholder_is_not_a_selection_prompt() {
        assert_eq!(
            classify_activity_for_agent(
                &AgentClass::Codex,
                &fixture("codex_dynamic_placeholder_idle.txt")
            ),
            AgentTurn::Idle
        );
    }

    /// Every fixture below is a real `tmux capture-pane` frame from the
    /// recorded sessions described in `docs/research/agent-goal-indicators.md`.
    #[test]
    fn captured_codex_goal_footers_map_to_their_goal_phase() {
        for (fixture_name, expected) in [
            (
                "codex_goal_pursuing_warning_footer.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            // The originally reported bug: the footer ends with a warning
            // notice after the goal segment, and the turn is still Working.
            (
                "codex_goal_paused_while_turn_finishes.txt",
                GoalEvidence::State(GoalState::Paused),
            ),
            (
                "codex_goal_paused_after_interrupt.txt",
                GoalEvidence::State(GoalState::Paused),
            ),
            (
                "codex_goal_stalled_narrow.txt",
                GoalEvidence::State(GoalState::Blocked),
            ),
            (
                "codex_goal_achieved_warning_footer.txt",
                GoalEvidence::State(GoalState::Reached),
            ),
            ("codex_goal_cleared.txt", GoalEvidence::Inactive),
            ("codex_no_goal_metadata_footer.txt", GoalEvidence::Inactive),
            (
                "codex_goal_active_wide_footer.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            // Codex 0.157.1 adds a separate hint row below the live status.
            // These three excerpts are from the same real S17 goal lifecycle.
            (
                "codex_goal_two_line_active.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            (
                "codex_goal_two_line_paused.txt",
                GoalEvidence::State(GoalState::Paused),
            ),
            (
                "codex_goal_two_line_resumed.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            (
                "codex_goal_achieved_wide_footer.txt",
                GoalEvidence::State(GoalState::Reached),
            ),
        ] {
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Codex, &fixture(fixture_name)),
                expected,
                "{fixture_name}"
            );
        }
    }

    #[test]
    fn every_codex_footer_goal_phase_is_recognized_between_other_segments() {
        for (segment, expected_state) in [
            ("Pursuing goal (1h 5m)", GoalState::Active),
            ("Goal paused (/goal resume)", GoalState::Paused),
            ("Goal stalled (/goal resume)", GoalState::Blocked),
            ("Goal blocked (/goal resume)", GoalState::Blocked),
            (
                "Goal hit usage limits (/goal resume)",
                GoalState::UsageLimited,
            ),
            ("Goal unmet (12m)", GoalState::UsageLimited),
            ("Goal achieved (20m)", GoalState::Reached),
        ] {
            let screen = format!(
                "• Done\n\n› Ask Codex to do anything\n\n  model · workspace · Ready · Conte… {segment}    ⚠ 1 warning · f2 to view"
            );
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Codex, &screen),
                GoalEvidence::State(expected_state),
                "{segment}"
            );
        }
    }

    /// Transcript rows, command output, and prose that quote goal wording are
    /// never goal evidence: only the footer below the composer is.
    #[test]
    fn codex_goal_wording_outside_the_footer_is_ignored() {
        let transcript_mentions = "\
• Goal paused Objective: Create files one at a time. Time: 1m.
The footer says Pursuing goal (16m) in the bottom-right corner.
Goal achieved (3m)
• Goal cleared

› Ask Codex to do anything

  model · workspace · Working · Context 88% left … Pursuing goal (19s)";
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Codex, transcript_mentions),
            GoalEvidence::State(GoalState::Active)
        );

        // No composer above the last row: that row is not the footer, even
        // when it spells a goal phase.
        for screen in [
            "Goal paused (/goal resume)",
            "model · workspace · Pursuing goal (5m)\nCogitating (esc to interrupt)",
            "",
        ] {
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Codex, screen),
                GoalEvidence::Unknown,
                "{screen:?}"
            );
        }
    }

    /// A popup that replaces the footer (selection-menu hints, slash-command
    /// lists) is inconclusive rather than proof that the goal ended.
    #[test]
    fn codex_overlays_that_replace_the_footer_are_inconclusive() {
        for screen in [
            "› 1. Trust and continue\n  2. Quit\n\n  enter continue · esc quit",
            "› /goal\n\n  /goal   set or view the goal for a long-running task",
            "› Ask Codex to do anything\n\n  ? for shortcuts   ⚠ 1 warning · f2 to view",
        ] {
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Codex, screen),
                GoalEvidence::Unknown,
                "{screen:?}"
            );
        }
    }

    #[test]
    fn captured_claude_code_goal_screens_map_to_their_goal_phase() {
        for (fixture_name, expected) in [
            (
                "claude_goal_active_working.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            (
                "claude_goal_active_shared_indicator_row.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            // Esc does not pause a Claude Code goal: the indicator stays.
            (
                "claude_goal_interrupted_still_active.txt",
                GoalEvidence::State(GoalState::Active),
            ),
            (
                "claude_goal_paused_checks_capped.txt",
                GoalEvidence::State(GoalState::Paused),
            ),
            (
                "claude_goal_achieved.txt",
                GoalEvidence::State(GoalState::Reached),
            ),
            ("claude_goal_cleared.txt", GoalEvidence::Inactive),
            ("claude_no_goal_idle.txt", GoalEvidence::Inactive),
        ] {
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Claude, &fixture(fixture_name)),
                expected,
                "{fixture_name}"
            );
        }
    }

    const CLAUDE_COMPOSER: &str = "\
────────────────────────────────────────
❯
────────────────────────────────────────
  ⏵⏵ auto mode on (shift+tab to cycle)";

    #[test]
    fn claude_goal_indicator_below_composer_is_detected() {
        let screen = "✻ Connection refused · Retrying in 3s\n\
────────────────────────────────────────\n\
❯\n\
────────────────────────────────────────\n\
  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt\n\
                        ◎ /goal active (33s)";
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, screen),
            GoalEvidence::State(GoalState::Active)
        );
    }

    #[test]
    fn claude_goal_below_composer_requires_permission_footer() {
        let screen = "ordinary output\n\
────────────────────────────────────────\n\
❯\n\
────────────────────────────────────────\n\
  unrelated content\n\
                        ◎ /goal active (33s)";
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, screen),
            GoalEvidence::Inactive
        );
    }

    #[test]
    fn claude_code_goal_notices_only_count_inside_the_current_turn() {
        let resumed_after_pause = format!(
            "● Goal paused · usage limit reached · send a message after it resets to continue\n\
             ❯ continue\n\
             ● Working on it again.\n\
             {:>40}\n{CLAUDE_COMPOSER}",
            "◎ /goal active (4m)"
        );
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, &resumed_after_pause),
            GoalEvidence::State(GoalState::Active)
        );

        let usage_limited = format!(
            "● Goal paused · usage limit reached · continues automatically when it resets\n\
             ✻ Baked for 1m 59s · done 12:45 AM\n\
             {:>40}\n{CLAUDE_COMPOSER}",
            "◎ /goal active (4m)"
        );
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, &usage_limited),
            GoalEvidence::State(GoalState::UsageLimited)
        );

        let failed = format!(
            "✗ Goal could not be achieved (3m · 2 turns)\n\
             ✻ Worked for 3m · done 12:45 AM\n\n{CLAUDE_COMPOSER}"
        );
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, &failed),
            GoalEvidence::State(GoalState::Blocked)
        );

        // An achievement from an earlier turn is not current.
        let later_prompt = format!(
            "✔ Goal achieved (3m · 2 turns · 2.6k tokens)\n❯ thanks\n● You're welcome.\n\n{CLAUDE_COMPOSER}"
        );
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, &later_prompt),
            GoalEvidence::Inactive
        );
    }

    #[test]
    fn claude_code_without_a_visible_composer_is_inconclusive() {
        for screen in [
            "◎ /goal active (11s)",
            "● Goal paused · a hook ended the turn · send a message to continue",
            "Do you want to proceed?\n❯ 1. Yes\n  2. No",
        ] {
            assert_eq!(
                goal_evidence_for_agent(&AgentClass::Claude, screen),
                GoalEvidence::Unknown,
                "{screen:?}"
            );
        }
    }

    #[test]
    fn claude_code_goal_wording_outside_the_indicator_row_is_ignored() {
        let screen = format!(
            "● The footer shows ◎ /goal active (11s) while a goal runs.\n{:>40}\n{CLAUDE_COMPOSER}",
            "● high · /effort"
        );
        assert_eq!(
            goal_evidence_for_agent(&AgentClass::Claude, &screen),
            GoalEvidence::Inactive
        );
    }

    #[test]
    fn classify_process_name_matches_known_signatures() {
        assert_eq!(
            classify_process_name_with_extra("claude", &[]),
            Some(AgentClass::Claude)
        );
        assert_eq!(
            classify_process_name_with_extra("codex", &[]),
            Some(AgentClass::Codex)
        );
        assert_eq!(
            classify_process_name_with_extra("agy", &[]),
            Some(AgentClass::Antigravity)
        );
        assert_eq!(
            classify_process_name_with_extra("antimatter", &[]),
            Some(AgentClass::Antigravity)
        );
        assert_eq!(
            classify_process_name_with_extra("opencode", &[]),
            Some(AgentClass::Other("opencode".to_string()))
        );
        assert_eq!(
            classify_process_name_with_extra("aider", &[]),
            Some(AgentClass::Other("aider".to_string()))
        );
        assert_eq!(classify_process_name_with_extra("bash", &[]), None);
    }

    #[test]
    fn detailed_classification_retains_the_bounded_line_that_justified_it() {
        let classification = classify_activity_for_agent_detailed(
            &AgentClass::Codex,
            "older transcript\nWorking (esc to interrupt)\u{7}\nSend a message",
        );

        assert_eq!(classification.turn, AgentTurn::Working);
        assert_eq!(classification.evidence, ActivityEvidence::InterruptMarker);
        assert_eq!(
            classification.matched_line.as_deref(),
            Some("Working (esc to interrupt)�")
        );

        let idle = classify_activity_for_agent_detailed(
            &AgentClass::Codex,
            "completed transcript\nSend a message",
        );
        assert_eq!(idle.evidence, ActivityEvidence::NoActiveMarker);
        assert_eq!(idle.matched_line, None);
        let no_match_rule = idle.evidence.description();
        for checked_rule in [
            "interrupt marker",
            "provider live-status",
            "background-wait",
            "post-turn running-suffix",
            "confirmation",
            "Claude folder-trust",
            "selection",
        ] {
            assert!(
                no_match_rule.contains(checked_rule),
                "idle explanation must name the checked {checked_rule} rule"
            );
        }
    }

    #[test]
    fn detailed_goal_classification_retains_the_provider_status_line() {
        let classification = goal_evidence_for_agent_detailed(
            &AgentClass::Codex,
            "old output\n› Send a message\nmodel · workspace · Pursuing goal (16m)",
        );

        assert_eq!(
            classification.evidence,
            GoalEvidence::State(GoalState::Active)
        );
        assert_eq!(
            classification.matched_line.as_deref(),
            Some("model · workspace · Pursuing goal (16m)")
        );
        assert_eq!(
            classification.matched_rule,
            Some(GoalEvidenceRule::CodexFooterGoalSegment)
        );
        assert_eq!(classification.matched_pattern, Some("pursuing goal ("));
        assert!(classification
            .matched_rule
            .unwrap()
            .description()
            .contains("below its composer"));
    }

    #[test]
    fn process_matches_retain_the_exact_registry_signature() {
        let matched = match_process_name_with_extra("codex-host", &[])
            .expect("the built-in Codex substring should match");

        assert_eq!(matched.class, AgentClass::Codex);
        assert_eq!(matched.matched_signature, "codex");
    }

    /// `identify_agent` walks a *real* process tree (sysinfo has no fake
    /// backend to inject a synthetic one), so the meaningful thing this
    /// integration-style test can assert without a real agent CLI
    /// installed is the negative case: a plain child with no
    /// `claude`/`codex`/etc. descendant of its own returns `None` rather
    /// than panicking or false-matching.
    ///
    /// Deliberately scoped to a controlled child's own pid rather than
    /// `std::process::id()` -- the *test binary's* pid is shared ambient
    /// state every test in this module runs under, and cargo's default
    /// parallel test execution means another test's own spawned
    /// subprocess (e.g. the wrapper/native pair below) can be alive as a
    /// descendant of the test binary at the same moment this assertion
    /// runs, which would make this test flaky through no fault of its own.
    #[test]
    fn identify_agent_returns_none_when_no_agent_descendant_exists() {
        let mut plain_child = std::process::Command::new("sleep")
            .arg("2")
            .spawn()
            .expect("spawn plain child");

        let mut system = System::new_all();
        system.refresh_all();
        assert_eq!(
            identify_agent(&system, Pid::from_u32(plain_child.id())),
            None
        );

        let _ = plain_child.kill();
        let _ = plain_child.wait();
    }

    /// Reproduces a real installer shape (Bun's global bin shim): a launcher
    /// invoked as `node <path-ending-in-codex>` sits directly on the pane's
    /// shell, matched only by unwrapping its argv (`identifying_process_names`),
    /// and it *spawns* the real native CLI as a further child rather than
    /// exec-replacing itself. The launcher's own kernel name is "node" -- it
    /// never held a transcript file open, so picking it left every later
    /// session-ID discovery permanently empty. The native child, one level
    /// deeper, must win even though it's not the shallowest match.
    ///
    /// Unix-only: the wrapper and native binaries here are `#!/bin/sh`
    /// scripts made executable via `PermissionsExt::from_mode`, which
    /// Windows has no equivalent of -- same justification as
    /// `ilium-detect/tests/script_agent_identity.rs`'s file-level
    /// `#![cfg(unix)]`.
    #[test]
    #[cfg(unix)]
    fn identify_agent_prefers_a_native_child_over_an_interpreter_wrapper_match() {
        use ilium_platform::process_control::{prepare_process_tree, ProcessTreeGuard};
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        struct OwnedWrapper {
            child: Child,
            process_tree: Option<ProcessTreeGuard>,
        }

        impl Drop for OwnedWrapper {
            fn drop(&mut self) {
                // Close the parent's release pipe, then signal the owned group
                // before reaping its leader: its numeric identity stays reserved.
                drop(self.child.stdin.take());
                if let Some(process_tree) = self.process_tree.as_mut() {
                    let _ = process_tree.terminate();
                } else {
                    let _ = self.child.kill();
                }
                let _ = self.child.wait();
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let node_path = tmp.path().join("node");
        let native_path = tmp.path().join("codex-native");
        let readiness_path = tmp.path().join("native-ready");
        // The native shell stays alive until its parent-owned pipe closes.
        // Builtin read avoids an unrelated sleep descendant or fixed lifetime.
        std::fs::write(
            &native_path,
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$1\"\nIFS= read -r release\n",
        )
        .expect("write native script");
        std::fs::write(
            &node_path,
            "#!/bin/sh\nexec 3<&0\n\"$2\" \"$3\" <&3 &\nwait\n",
        )
        .expect("write wrapper script");
        std::fs::set_permissions(&node_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wrapper");
        std::fs::set_permissions(&native_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod native");

        // The first argument identifies the interpreter wrapper, like Bun's
        // shim. Explicit stdin inheritance keeps the background child on the
        // release pipe instead of the shell's default /dev/null. Preserve
        // it on fd3 before the asynchronous list resets its own stdin.
        let mut command = Command::new(&node_path);
        command
            .arg(tmp.path().join("codex-shim"))
            .arg(&native_path)
            .arg(&readiness_path)
            .stdin(Stdio::piped());
        prepare_process_tree(&mut command);
        let child = ilium_test_fixtures::spawn_fixture(&mut command).expect("spawn wrapper");
        let mut wrapper = OwnedWrapper {
            child,
            process_tree: None,
        };
        wrapper.process_tree =
            Some(ProcessTreeGuard::attach(wrapper.child.id()).expect("own wrapper process tree"));

        let deadline = Instant::now() + Duration::from_secs(5);
        let native_process_id = loop {
            if let Ok(text) = std::fs::read_to_string(&readiness_path) {
                if let Ok(process_id) = text.trim().parse::<u32>() {
                    break process_id;
                }
            }
            assert!(
                Instant::now() < deadline,
                "native child did not become ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        let mut system = System::new_all();
        system.refresh_all();
        let identity = identify_agent(&system, Pid::from_u32(wrapper.child.id()));
        // Cleanup precedes assertions, and the guard also handles earlier panics.
        drop(wrapper);
        let identity =
            identity.expect("the native child must be found as a codex-matching descendant");
        assert_eq!(identity.class, AgentClass::Codex);
        assert_eq!(identity.process_name, "codex-native");
        assert_eq!(identity.pid, native_process_id);
    }

    /// A name that matches no built-in signature is only classified once a
    /// matching extra (e.g. user-configured) signature is supplied
    /// alongside the built-in table -- this is the registry extension
    /// point `ilium-server/src/config.rs`'s custom signatures ride on.
    #[test]
    fn classify_process_name_with_extra_matches_a_caller_supplied_signature() {
        let custom = AgentSignature {
            name_substring: Cow::Owned("mytool".to_string()),
            class_of: |matched_name| AgentClass::Other(matched_name.to_string()),
        };

        assert_eq!(classify_process_name_with_extra("mytool", &[]), None);
        assert_eq!(
            classify_process_name_with_extra("mytool", &[custom]),
            Some(AgentClass::Other("mytool".to_string()))
        );
    }

    /// A built-in signature always wins over an extra one for the same
    /// substring -- extras extend the registry, they never shadow it.
    #[test]
    fn classify_process_name_with_extra_never_shadows_a_built_in_signature() {
        let custom = AgentSignature {
            name_substring: Cow::Owned("claude".to_string()),
            class_of: |matched_name| AgentClass::Other(matched_name.to_string()),
        };

        assert_eq!(
            classify_process_name_with_extra("claude", &[custom]),
            Some(AgentClass::Claude)
        );
    }
}

#[cfg(test)]
mod shell_option_identity_tests {
    use super::*;
    // Add inside the existing pure detector test module.
    #[test]
    fn shell_option_operands_cannot_impersonate_an_agent() {
        for arguments in [
            vec!["fish", "--command", "codex; printf returned"],
            vec!["fish", "--command", "codex $(printf argument)"],
            vec!["bash", "--rcfile", "/tmp/codex"],
            vec!["bash", "--rcfile", "/tmp/codex", "-c", "echo unrelated"],
            vec!["bash", "--init-file", "/tmp/claude"],
            vec!["bash", "-o", "codex"],
            vec!["bash", "--command", "codex"],
        ] {
            let arguments: Vec<std::ffi::OsString> =
                arguments.into_iter().map(Into::into).collect();
            assert_eq!(interpreted_program_name(&arguments), None, "{arguments:?}");
        }
        let simple: Vec<std::ffi::OsString> =
            ["fish", "--command", "'/tmp/codex' --prompt 'literal ;'"]
                .into_iter()
                .map(Into::into)
                .collect();
        assert_eq!(interpreted_program_name(&simple).as_deref(), Some("codex"));
    }

    #[test]
    fn interpreter_option_terminator_keeps_next_operand_literal() {
        for interpreter in ["sh", "bash", "fish", "node", "bun", "env", "python3"] {
            let arguments: Vec<std::ffi::OsString> = [
                interpreter,
                "--",
                "/tmp/path with spaces/codex",
                "-c",
                "ignored config",
            ]
            .into_iter()
            .map(Into::into)
            .collect();
            assert_eq!(
                interpreted_program_name(&arguments).as_deref(),
                Some("codex")
            );
        }
        let dash_script: Vec<std::ffi::OsString> = ["sh", "--", "-c", "codex; echo unrelated"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(
            interpreted_program_name(&dash_script).as_deref(),
            Some("-c")
        );
        assert!(classify_process_name_with_extra("-c", &[]).is_none());
    }
}
