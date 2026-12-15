//! Cross-frame cache of composed sidebar pane-row labels (ledger P07).
//!
//! A spinner frame changes one cell of a working pane's row, yet composing
//! the row rebuilds its title chain (queue, countdown, custom label, icons,
//! bookmark, frozen marker, agent prefix), identity glyph and long-term slot.
//! This cache keeps each drawn pane row's four-span label (identity,
//! long-term slot, right-now slot, title) from the previous frame and reuses
//! it when every input of the three non-animated spans is unchanged. The
//! right-now slot (span 2) is always recomputed, so the animation itself is
//! never cached.
//!
//! The key is compared by value, never by revision counters: no single
//! counter covers every input (the tree is mutated in place and several
//! client maps are rebuilt every frame). Clock-driven inputs enter the key
//! only through what they produce (countdown seconds, Done-pulse parity,
//! title-loading frame, terminal-activity phase, freshness warning), so a
//! clock tick that changes none of those still hits.
//!
//! Row layout, density padding, the creation flash and the branch line are
//! applied after the cache on every frame: `layout_tree_row` records
//! hit-test geometry, so it must run each frame.
//!
//! On a miss the freshly composed label is stored only if its span 2 equals
//! the separately computed slot; any divergence leaves that row uncached
//! rather than risk a stale cell.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use ilium_core::{NodeId, PaneProgress, PaneStatus};
use ratatui::text::{Line, Span};

use crate::agent_monitoring::{AgentMonitoringMode, AttentionRunningIndicator};
use crate::config::AgentIdentifierSettings;
use crate::icon_settings::IconSettings;
use crate::terminal_activity::TerminalActivityPhase;

/// Index of the right-now (animated) slot in a pane-row label.
pub(crate) const ACTIVITY_SPAN_INDEX: usize = 2;
/// Spans in a pane-row label: identity, long-term, right-now, title.
const PANE_LABEL_SPAN_COUNT: usize = 4;

/// Small frame-wide settings that change how every pane label is composed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowCacheFlags {
    pub(crate) agent_identifiers: AgentIdentifierSettings,
    pub(crate) use_stable_glyphs: bool,
    pub(crate) agent_monitoring_mode: AgentMonitoringMode,
    pub(crate) attention_progress_reports: bool,
    pub(crate) attention_running_indicator: AttentionRunningIndicator,
    pub(crate) show_inferred_title_icons: bool,
    /// Custom mode with the blocking-error "Second icon" display.
    pub(crate) custom_second_icon: bool,
}

/// Per-row inputs that are small and `Copy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PaneRowScalars {
    pub(crate) is_bookmarked: bool,
    pub(crate) has_activity_since_focus: bool,
    /// The pane is the currently viewed pane (suppresses unread bold).
    pub(crate) is_focused: bool,
    pub(crate) prompt_queue_len: usize,
    /// Whole seconds left on a pending scheduled input, exactly as the
    /// countdown text rounds them; `None` when nothing is scheduled.
    pub(crate) countdown_seconds: Option<u64>,
    /// `Some(parked)` while the pane waits for a shared resource.
    pub(crate) resource_wait: Option<bool>,
    pub(crate) frozen: bool,
    /// Auto-naming animation frame, only while a title is being inferred.
    pub(crate) title_loading_frame: Option<usize>,
    pub(crate) terminal_phase: Option<TerminalActivityPhase>,
    /// Done-pulse boldness parity, only for Done agents.
    pub(crate) done_pulse_on: Option<bool>,
    pub(crate) freshness_warning: bool,
}

/// Every input of a pane row's identity, long-term slot and title, borrowed
/// from the live frame. Node fields such as `activity_revision` are left out
/// on purpose: they change on every output burst but never reach the label
/// except through `has_activity_since_focus`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PaneRowKey<'a> {
    pub(crate) scalars: PaneRowScalars,
    /// `display_title` for the current panel width (name or short name).
    pub(crate) title: &'a str,
    pub(crate) inferred_icon: Option<&'a str>,
    pub(crate) status: &'a PaneStatus,
    pub(crate) progress: &'a [PaneProgress],
    pub(crate) editor_filename: Option<&'a str>,
    pub(crate) custom_label: Option<(&'a str, &'a str)>,
    pub(crate) agent_model: Option<&'a str>,
}

/// Owned copy of a [`PaneRowKey`], kept with its cached label.
#[derive(Debug)]
struct StoredKey {
    scalars: PaneRowScalars,
    title: String,
    inferred_icon: Option<String>,
    status: PaneStatus,
    progress: Vec<PaneProgress>,
    editor_filename: Option<String>,
    custom_label: Option<(String, String)>,
    agent_model: Option<String>,
}

impl StoredKey {
    fn from_key(key: &PaneRowKey<'_>) -> Self {
        Self {
            scalars: key.scalars,
            title: key.title.to_owned(),
            inferred_icon: key.inferred_icon.map(str::to_owned),
            status: key.status.clone(),
            progress: key.progress.to_vec(),
            editor_filename: key.editor_filename.map(str::to_owned),
            custom_label: key
                .custom_label
                .map(|(icon, name)| (icon.to_owned(), name.to_owned())),
            agent_model: key.agent_model.map(str::to_owned),
        }
    }

    fn matches(&self, key: &PaneRowKey<'_>) -> bool {
        self.scalars == key.scalars
            && self.title == key.title
            && self.inferred_icon.as_deref() == key.inferred_icon
            && self.status == *key.status
            && self.progress.as_slice() == key.progress
            && self.editor_filename.as_deref() == key.editor_filename
            && self
                .custom_label
                .as_ref()
                .map(|(icon, name)| (icon.as_str(), name.as_str()))
                == key.custom_label
            && self.agent_model.as_deref() == key.agent_model
    }
}

#[derive(Debug)]
struct Entry {
    key: StoredKey,
    label: Line<'static>,
    generation: u64,
}

/// Frame-wide settings the entries were composed under.
#[derive(Debug)]
struct StoredSettings {
    icons: IconSettings,
    flags: RowCacheFlags,
}

/// The cache for one thread's renders. Entries for rows not drawn in the
/// latest frame are dropped, so it never holds more than the drawn rows.
#[derive(Debug, Default)]
pub(crate) struct PaneRowCache {
    settings: Option<StoredSettings>,
    generation: u64,
    entries: HashMap<NodeId, Entry>,
}

impl PaneRowCache {
    /// Starts a frame; any settings change empties the cache.
    pub(crate) fn begin_frame(&mut self, icons: &IconSettings, flags: RowCacheFlags) {
        self.generation = self.generation.wrapping_add(1);
        let unchanged = self
            .settings
            .as_ref()
            .is_some_and(|stored| stored.flags == flags && stored.icons == *icons);
        if !unchanged {
            self.entries.clear();
            self.settings = Some(StoredSettings {
                icons: icons.clone(),
                flags,
            });
        }
    }

    /// The cached label for `pane_id` with `activity` patched into its
    /// right-now slot, if every key input is unchanged. A miss hands
    /// `activity` back so the caller can store the fresh composition.
    pub(crate) fn lookup(
        &mut self,
        pane_id: NodeId,
        key: &PaneRowKey<'_>,
        activity: Span<'static>,
    ) -> Result<Line<'static>, Span<'static>> {
        let generation = self.generation;
        let Some(entry) = self
            .entries
            .get_mut(&pane_id)
            .filter(|entry| entry.key.matches(key))
        else {
            return Err(activity);
        };
        let mut label = entry.label.clone();
        let Some(slot) = label.spans.get_mut(ACTIVITY_SPAN_INDEX) else {
            return Err(activity);
        };
        *slot = activity;
        entry.generation = generation;
        record(&ROW_CACHE_HITS);
        Ok(label)
    }

    /// Records a freshly composed label. It is kept only if it has the
    /// four-span shape and its right-now slot is exactly `activity`, the
    /// value a later hit would patch in; otherwise the row stays uncached.
    pub(crate) fn store(
        &mut self,
        pane_id: NodeId,
        key: &PaneRowKey<'_>,
        label: &Line<'static>,
        activity: &Span<'static>,
    ) {
        record(&ROW_CACHE_COMPOSITIONS);
        let consistent = label.spans.len() == PANE_LABEL_SPAN_COUNT
            && label.spans.get(ACTIVITY_SPAN_INDEX) == Some(activity);
        if !consistent {
            record(&ROW_CACHE_REJECTIONS);
            self.entries.remove(&pane_id);
            return;
        }
        self.entries.insert(
            pane_id,
            Entry {
                key: StoredKey::from_key(key),
                label: label.clone(),
                generation: self.generation,
            },
        );
    }

    /// Drops entries for rows that were not drawn this frame.
    pub(crate) fn end_frame(&mut self) {
        let generation = self.generation;
        self.entries
            .retain(|_, entry| entry.generation == generation);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

thread_local! {
    static PANE_ROW_CACHE: RefCell<PaneRowCache> = RefCell::new(PaneRowCache::default());
    /// Test and benchmark switch; production always caches.
    static ROW_CACHE_ENABLED: Cell<bool> = const { Cell::new(true) };
    static ROW_CACHE_HITS: Cell<u64> = const { Cell::new(0) };
    static ROW_CACHE_COMPOSITIONS: Cell<u64> = const { Cell::new(0) };
    static ROW_CACHE_REJECTIONS: Cell<u64> = const { Cell::new(0) };
}

fn record(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    counter.with(|count| count.set(count.get().wrapping_add(1)));
}

/// Runs `operation` with this thread's cache, or with `None` when caching is
/// switched off or the cache is already in use (a nested render).
pub(crate) fn with_pane_row_cache<R>(operation: impl FnOnce(Option<&mut PaneRowCache>) -> R) -> R {
    if !ROW_CACHE_ENABLED.with(Cell::get) {
        return operation(None);
    }
    PANE_ROW_CACHE.with(|cache| match cache.try_borrow_mut() {
        Ok(mut cache) => operation(Some(&mut *cache)),
        Err(_) => operation(None),
    })
}

/// Test-only: switch the cache off (or back on) on this thread; switching
/// also empties it so measurements start cold.
#[cfg(test)]
pub(crate) fn set_row_cache_enabled(enabled: bool) {
    ROW_CACHE_ENABLED.with(|flag| flag.set(enabled));
    PANE_ROW_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            *cache = PaneRowCache::default();
        }
    });
}

/// Test-only counters: (hits, compositions, rejected compositions).
#[cfg(test)]
pub(crate) fn row_cache_counters() -> (u64, u64, u64) {
    (
        ROW_CACHE_HITS.with(Cell::get),
        ROW_CACHE_COMPOSITIONS.with(Cell::get),
        ROW_CACHE_REJECTIONS.with(Cell::get),
    )
}

/// Test-only: entries currently held on this thread.
#[cfg(test)]
pub(crate) fn row_cache_len() -> usize {
    PANE_ROW_CACHE.with(|cache| cache.try_borrow().map_or(0, |cache| cache.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ilium_core::{AgentActivity, AgentClass};
    use ratatui::style::{Color, Style};

    fn flags() -> RowCacheFlags {
        RowCacheFlags {
            agent_identifiers: AgentIdentifierSettings::default(),
            use_stable_glyphs: false,
            agent_monitoring_mode: AgentMonitoringMode::Normal,
            attention_progress_reports: true,
            attention_running_indicator: AttentionRunningIndicator::default(),
            show_inferred_title_icons: false,
            custom_second_icon: false,
        }
    }

    fn scalars() -> PaneRowScalars {
        PaneRowScalars {
            is_bookmarked: false,
            has_activity_since_focus: false,
            is_focused: false,
            prompt_queue_len: 0,
            countdown_seconds: None,
            resource_wait: None,
            frozen: false,
            title_loading_frame: None,
            terminal_phase: None,
            done_pulse_on: None,
            freshness_warning: false,
        }
    }

    fn label(activity: &str, title: &str) -> Line<'static> {
        Line::from(vec![
            Span::raw("A "),
            Span::raw("  "),
            Span::raw(activity.to_owned()),
            Span::raw(title.to_owned()),
        ])
    }

    #[test]
    fn hit_patches_only_the_activity_slot_and_misses_on_any_key_change() {
        let status = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        let done = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None);
        let key = PaneRowKey {
            scalars: scalars(),
            title: "pane",
            inferred_icon: None,
            status: &status,
            progress: &[],
            editor_filename: None,
            custom_label: None,
            agent_model: None,
        };
        let pane = NodeId(7);
        let mut cache = PaneRowCache::default();
        cache.begin_frame(&IconSettings::default(), flags());
        assert!(cache.lookup(pane, &key, Span::raw("x ")).is_err());
        cache.store(pane, &key, &label("a ", "pane"), &Span::raw("a "));
        let hit = cache.lookup(pane, &key, Span::raw("b ")).unwrap();
        assert_eq!(hit, label("b ", "pane"));

        let variants = [
            PaneRowKey {
                title: "renamed",
                ..key
            },
            PaneRowKey {
                status: &done,
                ..key
            },
            PaneRowKey {
                inferred_icon: Some("*"),
                ..key
            },
            PaneRowKey {
                editor_filename: Some("file.rs"),
                ..key
            },
            PaneRowKey {
                custom_label: Some(("i", "n")),
                ..key
            },
            PaneRowKey {
                agent_model: Some("model"),
                ..key
            },
            PaneRowKey {
                scalars: PaneRowScalars {
                    countdown_seconds: Some(3),
                    ..scalars()
                },
                ..key
            },
            PaneRowKey {
                scalars: PaneRowScalars {
                    done_pulse_on: Some(true),
                    ..scalars()
                },
                ..key
            },
            PaneRowKey {
                scalars: PaneRowScalars {
                    terminal_phase: Some(TerminalActivityPhase::Fast),
                    ..scalars()
                },
                ..key
            },
        ];
        for variant in &variants {
            assert!(cache.lookup(pane, variant, Span::raw("c ")).is_err());
        }
    }

    #[test]
    fn settings_change_empties_and_undrawn_rows_are_evicted() {
        let status = PaneStatus::PlainShell;
        let key = PaneRowKey {
            scalars: scalars(),
            title: "shell",
            inferred_icon: None,
            status: &status,
            progress: &[],
            editor_filename: None,
            custom_label: None,
            agent_model: None,
        };
        let mut cache = PaneRowCache::default();
        cache.begin_frame(&IconSettings::default(), flags());
        cache.store(NodeId(1), &key, &label("  ", "shell"), &Span::raw("  "));
        cache.store(NodeId(2), &key, &label("  ", "shell"), &Span::raw("  "));
        cache.end_frame();
        assert_eq!(cache.len(), 2);

        // Only row 1 drawn in the next frame: row 2 is evicted.
        cache.begin_frame(&IconSettings::default(), flags());
        assert!(cache.lookup(NodeId(1), &key, Span::raw("  ")).is_ok());
        cache.end_frame();
        assert_eq!(cache.len(), 1);

        // Any frame-wide setting change empties the cache.
        cache.begin_frame(
            &IconSettings::default(),
            RowCacheFlags {
                use_stable_glyphs: true,
                ..flags()
            },
        );
        assert!(cache.lookup(NodeId(1), &key, Span::raw("  ")).is_err());
        let icons = IconSettings {
            terminal: "T".to_owned(),
            ..IconSettings::default()
        };
        cache.store(NodeId(1), &key, &label("  ", "shell"), &Span::raw("  "));
        cache.begin_frame(&icons, flags());
        assert!(cache.lookup(NodeId(1), &key, Span::raw("  ")).is_err());
    }

    #[test]
    fn inconsistent_activity_slot_is_never_cached() {
        let status = PaneStatus::PlainShell;
        let key = PaneRowKey {
            scalars: scalars(),
            title: "shell",
            inferred_icon: None,
            status: &status,
            progress: &[],
            editor_filename: None,
            custom_label: None,
            agent_model: None,
        };
        let mut cache = PaneRowCache::default();
        cache.begin_frame(&IconSettings::default(), flags());
        let styled = Span::styled("  ", Style::new().fg(Color::Yellow));
        cache.store(NodeId(1), &key, &label("  ", "shell"), &styled);
        assert!(cache.lookup(NodeId(1), &key, styled.clone()).is_err());
        // Wrong span count is rejected too.
        cache.store(NodeId(1), &key, &Line::from("shell"), &Span::raw("  "));
        assert!(cache.lookup(NodeId(1), &key, Span::raw("  ")).is_err());
    }
}
