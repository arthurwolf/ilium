//! Renders `ilium_core::Tree` as a `tui_tree_widget::Tree<NodeId>`.
//!
//! Expand/collapse state belongs to `tui_tree_widget::TreeState`, because
//! that widget also owns its visible-row and scrolling bookkeeping. Mouse
//! and keyboard handlers mutate the same state, so a collapsed group stays
//! collapsed until the user opens it again.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use ilium_core::{
    AgentActivity, AgentClass, AgentProvider, BuiltinAgentProvider, ContainerKind, Node, NodeId,
    NodeKind, NowSignal, PaneProgress, PaneStatus, ShellOutputPhase, Tree, ROOT_ID,
};
use ilium_ipc::WorkspaceGitStatus;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use ratatui::Frame;
use tui_tree_widget::{Tree as TreeWidget, TreeItem, TreeState};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::config::{AgentIdentifierMode, AgentIdentifierSettings, SidebarDensity, TreeOrder};
use crate::icon_settings::{IconSettings, IconTarget};
use crate::terminal_activity::{TerminalActivityPhase, TerminalActivityTracker};
use crate::theme;
use crate::tree_ordering;
use crate::tree_row_cache::{
    with_pane_row_cache, PaneRowCache, PaneRowKey, PaneRowScalars, RowCacheFlags,
};
use crate::tree_row_layout::{TreeRowElement, TreeRowLayout};
use crate::tree_transitions::{TreeRowMotion, TreeTransitions};

/// Braille spinner frames for an actively-`Working` agent pane, cycled by
/// elapsed wall-clock time so it animates smoothly across redraws
/// regardless of the (much slower) detection poll interval.
pub(crate) const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
pub(crate) const SPINNER_FRAME_MS: u128 = 90;
/// Row text shown in place of a tree entry's name while AI auto-naming runs.
pub(crate) const AUTO_NAMING_LABEL: &str = "{auto-naming}";
/// One-cell figure-eight loop for AI auto-naming: a two-dot braille comet
/// traces the eight dot positions of a 2x4 cell as an "8" (top loop, a
/// diagonal crossing, bottom loop). Eight frames, one cell wide.
pub(crate) const AUTO_NAMING_FRAMES: &[char] = &['⠃', '⠉', '⠘', '⠔', '⡄', '⣀', '⢠', '⠢'];
/// Half-period of the Attention-mode pulsing running dot.
const ATTENTION_PULSE_MS: u128 = 600;

/// The selected one-cell Angular loop for ordinary terminals with activity
/// inside the current sixty-second presentation window.
pub(crate) const TERMINAL_ACTIVITY_FRAMES: &[char] =
    &['⠋', '⠙', '⠚', '⠞', '⠖', '⠦', '⠴', '⠲', '⠳', '⠓'];

/// Every half-hour clock face in chronological order for a
/// `WaitingBackground` agent pane. The slower cadence keeps the full clock
/// sweep distinct from `Working`'s dense braille churn while clearly reading
/// as time passing for background work.
pub(crate) const BACKGROUND_CLOCK_FRAMES: &[char] = &[
    '🕛', '🕧', '🕐', '🕜', '🕑', '🕝', '🕒', '🕞', '🕓', '🕟', '🕔', '🕠', '🕕', '🕡', '🕖', '🕢',
    '🕗', '🕣', '🕘', '🕤', '🕙', '🕥', '🕚', '🕦',
];
pub(crate) const BACKGROUND_FRAME_MS: u128 = 220;

/// How long each half-cycle of the `Done` bell pulse lasts. Same glyph
/// every frame (a bell), only its boldness pulses -- reads as "ringing"
/// without any change in rendered width or color, so the tree row never
/// jitters and every agent status still shares one base text color.
pub(crate) const DONE_PULSE_MS: u128 = 450;

/// How long a freshly created node (a new shell/agent/editor pane, or a new
/// group) visually flashes after this client first observes it, so a click
/// on the creation toolbar is obviously followed by something appearing --
/// including every node from a multi-create burst, each flashing
/// independently from its own creation moment. See `App::recently_created`.
pub(crate) const RECENTLY_CREATED_PULSE_MS: u128 = 1400;
/// Half-cycle of the on/off flash within the pulse window (~4 flashes
/// total), the same wall-clock-driven-frame approach as `DONE_PULSE_MS`.
pub(crate) const RECENTLY_CREATED_PULSE_PHASE_MS: u128 = 175;

/// Fallback identifier for agent classes without their own configurable icon.
#[cfg(test)]
const AGENT_ICON: &str = "\u{1F916}";
/// Every row reserves the same display-cell width for its node-kind icon.
/// Emoji glyphs such as the robot/folder/pen often occupy two terminal
/// cells, while shell and activity glyphs occupy one; padding by display
/// width rather than byte or character count keeps the following text in a
/// single vertical column on terminals that support those glyphs.
const NODE_ICON_COLUMN_WIDTH: usize = 3;

/// Panel width (the outer tree `Rect`'s column count, borders and icon
/// columns included) at or above which a pane shows its long-form title
/// instead of its short-form one -- see `crate::naming::DualTitle` and
/// `display_title` below. Sits between the tree panel's default collapsed
/// width (25 columns: `layout::DEFAULT_UNFOCUSED_TREE_WIDTH` plus the shared-border
/// column) and its default expanded (focused/hovered) width of 45 columns,
/// so the default collapsed<->expanded transition is exactly the
/// thin<->wide switch this constant draws -- see `crate::layout::TreeWidthAnimation`.
/// A user-configured wider base width naturally shows the long title even
/// while collapsed, which is correct: the panel genuinely has the room.
const WIDE_TITLE_MIN_COLUMNS: u16 = 40;

/// The two-row action strip is always reserved at the bottom of the tree
/// panel so a mouse move can reveal it without shifting the tree rows: a
/// glyph-button row, plus a caption row that names whichever button the
/// pointer is actually over (blank otherwise, so it never nags).
const TOOLBAR_HEIGHT: u16 = 2;
const TOOLBAR_BUTTON_WIDTH: u16 = 4;
/// Two display cells hold an action glyph and the third is its spacer.
/// Every slot is explicitly cleared before its glyph is painted, so hovered
/// controls cannot reveal the title that previously occupied the same cells.
pub(crate) const ROW_ACTION_WIDTH: u16 = 3;

/// Actions available from the tree toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeToolbarAction {
    Search,
    Shell,
    /// One visible launcher for each built-in provider. Carrying the provider
    /// keeps this surface synchronized with the core agent registry.
    Agent(BuiltinAgentProvider),
    Editor,
    Board,
    Group,
    Project,
    Split,
    Folder,
    ActivityFilter,
    WeeklyUsage,
    /// Triggers `App::action_request_restructure` -- one independent LLM
    /// regroup-and-retitle call per non-empty project (see
    /// `crate::restructure`'s module docs). Anchored next to `Settings`
    /// rather than joining `LEFT_ALIGNED`: it acts on the whole session, not
    /// on one new pane, the same reason `Settings` is anchored separately.
    Restructure,
    Settings,
    /// A custom agent button. Carries the entry's index in the toolbar
    /// layout (stable for one frame, like a hit index); the layout entry holds
    /// the profile id. Custom agents are ordinary toolbar entries.
    CustomAgent(usize),
}

impl TreeToolbarAction {
    /// One distinct bit per built-in button, for the compact pending-spinner
    /// set. Custom agents track their pending state by profile id instead.
    pub(crate) fn pending_bit(self) -> u16 {
        if matches!(self, Self::CustomAgent(_)) {
            return 0;
        }
        1 << match self {
            Self::CustomAgent(_) => unreachable!("handled above"),
            Self::Search => 0,
            Self::Shell => 1,
            Self::Agent(BuiltinAgentProvider::Claude) => 2,
            Self::Agent(BuiltinAgentProvider::Codex) => 3,
            Self::Agent(BuiltinAgentProvider::Antigravity) => 4,
            Self::Editor => 5,
            Self::Board => 6,
            Self::Group => 7,
            Self::Project => 8,
            Self::Split => 9,
            Self::Folder => 10,
            Self::Restructure => 11,
            Self::Settings => 12,
            Self::ActivityFilter => 13,
            Self::WeeklyUsage => 14,
        }
    }

    /// The profile id of a custom agent button within `layout`.
    pub(crate) fn custom_profile_id(
        self,
        layout: &crate::tree_toolbar_layout::TreeToolbarLayout,
    ) -> Option<&str> {
        let Self::CustomAgent(index) = self else {
            return None;
        };
        match layout.entries.get(index)? {
            crate::tree_toolbar_layout::TreeToolbarEntry::CustomAgent(id) => Some(id),
            _ => None,
        }
    }

    /// Ordered left-aligned creation actions. Settings is intentionally not
    /// part of this list because its geometry is anchored independently.
    const LEFT_ALIGNED: [Self; 11] = [
        Self::Search,
        // Projects are a first-class top-level concept, so keep their
        // creation control within the narrow-panel visible prefix.
        Self::Project,
        Self::Shell,
        Self::Agent(BuiltinAgentProvider::Claude),
        Self::Agent(BuiltinAgentProvider::Codex),
        Self::Agent(BuiltinAgentProvider::Antigravity),
        Self::Editor,
        Self::Board,
        Self::Group,
        Self::Split,
        Self::Folder,
    ];

    /// Single glyph shown on the button. Agent launchers resolve through the
    /// same persisted icon assignment as their tree rows, keeping both
    /// surfaces synchronized when the user changes a provider icon.
    pub(crate) fn glyph(self, icons: &IconSettings) -> &str {
        match self {
            Self::Search => icons.glyph(IconTarget::ToolbarSearch),
            Self::WeeklyUsage => icons.glyph(IconTarget::ToolbarWeeklyUsage),
            Self::Shell => icons.glyph(IconTarget::Terminal),
            Self::Agent(BuiltinAgentProvider::Claude) => icons.glyph(IconTarget::Claude),
            Self::Agent(BuiltinAgentProvider::Codex) => icons.glyph(IconTarget::Codex),
            Self::Agent(BuiltinAgentProvider::Antigravity) => icons.glyph(IconTarget::Antigravity),
            Self::Editor => icons.glyph(IconTarget::Editor),
            Self::Board => icons.glyph(IconTarget::Board),
            Self::Group => icons.glyph(IconTarget::Group),
            Self::Project => icons.glyph(IconTarget::Project),
            Self::Split => icons.glyph(IconTarget::SplitVertical),
            Self::Folder => icons.glyph(IconTarget::Folder),
            Self::Restructure => icons.glyph(IconTarget::ToolbarRestructure),
            Self::Settings => icons.glyph(IconTarget::ToolbarSettings),
            Self::ActivityFilter => "👁",
            // The profile's own icon is drawn by the caller.
            Self::CustomAgent(_) => "✦",
        }
    }

    /// Accent color identifying this action, distinct enough from the
    /// others (and from the status colors already used for pane state --
    /// yellow/working, cyan/waiting, green/idle) that the five buttons read
    /// as five different things at a glance instead of one repeated shape.
    pub(crate) fn accent(self) -> Color {
        match self {
            Self::Search => Color::Cyan,
            Self::WeeklyUsage => Color::Cyan,
            Self::Shell => Color::Gray,
            Self::Agent(BuiltinAgentProvider::Claude) => Color::Rgb(0xd9, 0x77, 0x57),
            Self::Agent(BuiltinAgentProvider::Codex) => Color::Rgb(0x2c, 0xb6, 0x7d),
            Self::Agent(BuiltinAgentProvider::Antigravity) => Color::Rgb(0x9b, 0x7b, 0xff),
            Self::Editor => Color::Magenta,
            Self::Board => Color::Cyan,
            Self::Group => Color::Rgb(0x7a, 0xa2, 0xf7),
            Self::Project => Color::Cyan,
            Self::Split => Color::Rgb(0xbb, 0x9a, 0xf7),
            Self::Folder => Color::Cyan,
            Self::Restructure => Color::Yellow,
            Self::Settings => Color::Gray,
            Self::ActivityFilter => Color::Cyan,
            Self::CustomAgent(_) => Color::Cyan,
        }
    }

    /// Human-readable text shown live in the toolbar's caption row while
    /// hovered, and reused in the status bar if the action later fails.
    pub fn description(self) -> &'static str {
        match self {
            Self::Search => "search workspace",
            Self::WeeklyUsage => "agent usage",
            Self::Shell => "new shell",
            Self::Agent(provider) => provider.label(),
            Self::Editor => "new editor",
            Self::Board => "new board",
            Self::Group => "new group",
            Self::Project => "new project",
            Self::Split => "new split view",
            Self::Folder => "open folder",
            Self::Restructure => "restructure with AI",
            Self::Settings => "settings",
            Self::ActivityFilter => "show or hide inactive terminals",
            Self::CustomAgent(_) => "custom agent",
        }
    }
}

/// An action selected through the row-level hover controls (edit-pen,
/// up/down move arrows, close, then retitle).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeRowAction {
    Rename,
    MoveUp,
    MoveDown,
    Close,
    /// Manually (re-)triggers `App::action_request_retitle` -- an
    /// LLM-inferred title on demand, for any pane that has an automatic
    /// title source (an agent pane, or a plain terminal -- see
    /// `crate::terminal_naming`). A no-op with a status message for
    /// anything else (a group, an editor pane); see
    /// `App::action_request_retitle`'s own doc comment.
    Retitle,
    /// Restructures exactly one project with a separate AI call.
    ProjectRestructure,
    /// Project-row shortcut for `App::execute_context_action`'s
    /// `ContextMenuAction::AskForUpdate` fan-out: sends the fixed
    /// status-check prompt to every idle/done agent pane in this project.
    AskForUpdate,
}

impl TreeRowAction {
    /// Ordered set used for both rendering and hit testing -- left to right.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 7] = [
        Self::Rename,
        Self::MoveUp,
        Self::MoveDown,
        Self::Close,
        Self::Retitle,
        Self::ProjectRestructure,
        Self::AskForUpdate,
    ];

    /// The default, expressive UTF-8 icon for this action. These remain the
    /// standard sidebar controls; `stable_glyph` is only an explicit user
    /// preference for terminals that cannot render the emoji correctly.
    const fn icon_target(self) -> IconTarget {
        match self {
            Self::Rename => IconTarget::RowRename,
            Self::MoveUp => IconTarget::RowMoveUp,
            Self::MoveDown => IconTarget::RowMoveDown,
            Self::Close => IconTarget::RowClose,
            Self::Retitle => IconTarget::RowRetitle,
            Self::ProjectRestructure => IconTarget::RowProjectRestructure,
            Self::AskForUpdate => IconTarget::AskForUpdate,
        }
    }

    fn glyph(self, icons: &IconSettings, use_stable_glyphs: bool) -> &str {
        icons.glyph_for_display(self.icon_target(), use_stable_glyphs)
    }
}

/// Geometry and ordering for the trailing action cells on one tree row.
///
/// Rendering and mouse input both go through this type, so adding, removing,
/// or resizing an action cannot silently leave its click target somewhere
/// else. The strip is exactly as wide as the actions that apply to the row and
/// is flush with the list's right edge: the last applicable action (retitle
/// for agent panes, otherwise close) always sits in the rightmost slot, and
/// anything placed beside the strip, such as the cost indicators, hugs its
/// left side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeRowActionStrip {
    area: Rect,
}

impl TreeRowActionStrip {
    /// Resolves the strip for `action_count` actions, or none when there are
    /// no actions or the tree is too narrow to show every one without overlap.
    fn for_actions(area: Rect, action_count: usize) -> Option<Self> {
        let list = list_area(area);
        let width = u16::try_from(action_count)
            .ok()?
            .saturating_mul(ROW_ACTION_WIDTH);
        (width > 0 && list.width >= width).then_some(Self {
            area: Rect::new(list.right() - width, list.y, width, list.height),
        })
    }

    /// Returns the fixed slot for the action at `index` within the row's
    /// applicable actions, left to right.
    fn slot(self, index: u16, row: u16) -> Rect {
        Rect::new(
            self.area
                .x
                .saturating_add(index.saturating_mul(ROW_ACTION_WIDTH)),
            row,
            ROW_ACTION_WIDTH,
            1,
        )
    }

    /// Maps a coordinate back through the exact slot geometry used to draw.
    fn action_at(self, position: Position, actions: &[TreeRowAction]) -> Option<TreeRowAction> {
        if !self.area.contains(position) {
            return None;
        }
        let index = usize::from((position.x - self.area.x) / ROW_ACTION_WIDTH);
        actions.get(index).copied()
    }

    /// Paints each action and its cleanup spaces as one natural-width run.
    /// A wide emoji that replaces title text must carry the trailing blanks
    /// in the same terminal print operation: Ratatui otherwise treats its
    /// continuation cell as covered and can skip its separate cleanup diff.
    fn draw(
        self,
        buffer: &mut Buffer,
        row: u16,
        actions: &[TreeRowAction],
        style: Style,
        icons: &IconSettings,
        use_stable_glyphs: bool,
    ) {
        for (index, action) in actions.iter().enumerate() {
            let Ok(index) = u16::try_from(index) else {
                continue;
            };
            let slot = self.slot(index, row);

            // Clear every physical cell first. The title normally occupies
            // this region, so merely writing an emoji at the slot origin
            // would leave its old second/third characters visible.
            for column in slot.x..slot.right() {
                buffer[(column, row)].reset();
                buffer[(column, row)].set_symbol(" ").set_style(style);
            }

            let glyph = action.glyph(icons, use_stable_glyphs);
            let padding =
                usize::from(ROW_ACTION_WIDTH).saturating_sub(UnicodeWidthStr::width(glyph));
            // This is intentionally one `Cell` holding one full terminal
            // run. Its natural measured width is exactly the slot width,
            // so the emitted emoji and blanks replace every old title
            // character without synthetic forced-width behavior.
            let terminal_run = format!("{glyph}{}", " ".repeat(padding));
            buffer[(slot.x, row)]
                .set_symbol(&terminal_run)
                .set_style(style);
        }
    }
}

/// Exact node and screen row identified by tree hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeNodeHit {
    pub id: NodeId,
    pub row: u16,
    /// Zero-based line within the item: 0 is the title, 1 the worktree branch.
    pub line: u16,
}

/// Hit targets captured from the exact rows composed into one complete frame.
/// Labels/tree projections are borrowed during construction, never retained.
pub(crate) struct PaintedRowValues {
    pub node_id: NodeId,
    pub status: [Option<crate::status_icons::TooltipContent>; 3],
    pub worktree: Option<crate::status_icons::TooltipContent>,
    pub cost_title: String,
    pub cost_card: Option<std::sync::Arc<crate::cost_tracker::PreparedCostCard>>,
}
type TreeRowSlots = HashMap<NodeId, Vec<(TreeRowElement, usize, usize)>>;

pub(crate) struct PaintedTreeRows {
    list: Rect,
    area: Rect,
    toolbar: bool,
    rows: Vec<(TreeNodeHit, u16)>,
    monitoring_mode: crate::agent_monitoring::AgentMonitoringMode,
    layout_slots: Option<TreeRowSlots>,
    /// Custom-mode error presentation for this frame; decides whether the
    /// Second icon cell exists for painting and hit testing.
    blocking_error_display: crate::config::BlockingErrorDisplay,
    values: Vec<PaintedRowValues>,
    cost_option: crate::cost_settings::DisplayOption,
    selected_node: Option<NodeId>,
    action: Option<(TreeNodeHit, TreeRowActionStrip, &'static [TreeRowAction])>,
    // Release the declaration only after all retained row/value allocations.
    _metadata: Option<std::sync::Arc<ilium_execution::StorageAdmission>>,
}
impl PaintedTreeRows {
    /// A painted tree whose only facts are the rows it drew, one line-0 row per
    /// id in order, so redraw tests can say which panes were on screen.
    #[cfg(test)]
    pub(crate) fn drawn_rows_for_test(node_ids: &[NodeId]) -> Self {
        let rows: Vec<(TreeNodeHit, u16)> = node_ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let row = u16::try_from(index).unwrap_or(u16::MAX);
                (
                    TreeNodeHit {
                        id: *id,
                        row,
                        line: 0,
                    },
                    2,
                )
            })
            .collect();
        let height = u16::try_from(node_ids.len().max(1)).unwrap_or(u16::MAX);
        let area = Rect::new(0, 0, 80, height);
        Self {
            list: area,
            area,
            toolbar: false,
            rows,
            monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Custom,
            layout_slots: None,
            blocking_error_display: Default::default(),
            values: Vec::new(),
            cost_option: Default::default(),
            selected_node: None,
            action: None,
            _metadata: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn cost_row_for_test(
        id: NodeId,
        row: u16,
        title: String,
        card: std::sync::Arc<crate::cost_tracker::PreparedCostCard>,
        option: crate::cost_settings::DisplayOption,
        selected_node: Option<NodeId>,
    ) -> Self {
        let area = Rect::new(0, row.saturating_sub(1), 80, 4);
        Self {
            list: area,
            area,
            toolbar: false,
            rows: vec![(TreeNodeHit { id, row, line: 0 }, 2)],
            monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
            layout_slots: None,
            blocking_error_display: Default::default(),
            values: vec![PaintedRowValues {
                node_id: id,
                status: [None, None, None],
                worktree: None,
                cost_title: title,
                cost_card: Some(card),
            }],
            cost_option: option,
            selected_node,
            action: None,
            _metadata: None,
        }
    }
    fn capture(state: &TreeState<NodeId>, area: Rect, options: &TreeRenderOptions<'_>) -> Self {
        let list = list_area(area);
        let padding = match options.sidebar_density {
            SidebarDensity::Compact => 0,
            SidebarDensity::Standard => 1,
            SidebarDensity::Comfortable => 2,
        };
        let mut rows = Vec::with_capacity(usize::from(list.height));
        // A removal presentation uses an old tree with different row identities.
        if options
            .transitions
            .presentation_tree(options.elapsed_ms)
            .is_none()
        {
            for (path, first_row, height) in state.rendered_rows() {
                let Some(id) = path.last().copied() else {
                    continue;
                };
                // Entry motion translates live rows horizontally; their Y
                // coordinate and full-row semantic identity already match the
                // emitted frame. Only the old removal presentation above has
                // different row identities and must withhold semantic targets.
                let depth = u16::try_from(path.len().saturating_sub(1)).unwrap_or(u16::MAX);
                let label = list
                    .x
                    .saturating_add(depth)
                    .saturating_add(TREE_EXPAND_SYMBOL_WIDTH)
                    .saturating_add(padding);
                for line in 0..height {
                    let row = first_row.saturating_add(line);
                    if row >= list.bottom() {
                        break;
                    }
                    rows.push((TreeNodeHit { id, row, line }, label));
                }
            }
        }
        Self {
            list,
            area,
            toolbar: is_toolbar_visible(options.focused, options.hover.toolbar_hovered),
            _metadata: None,
            rows,
            monitoring_mode: options.agent_monitoring_mode,
            layout_slots: None,
            blocking_error_display: options
                .blocking_errors
                .map_or_else(Default::default, |errors| errors.custom_display),
            values: Vec::new(),
            cost_option: options
                .cost
                .map_or_else(Default::default, |cost| cost.settings.detail_card),
            selected_node: state.selected().last().copied(),
            action: None,
        }
    }
    pub(crate) fn rows_for_trace(&self) -> (Rect, Vec<TreeNodeHit>) {
        (self.list, self.rows.iter().map(|(hit, _)| *hit).collect())
    }
    pub(crate) fn node_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.rows
            .iter()
            .filter(|(hit, _)| hit.line == 0)
            .map(|(hit, _)| hit.id)
    }
    pub(crate) fn retain_values(&mut self, values: Vec<PaintedRowValues>) {
        self.values = values;
    }
    /// Paint into the same status cells whose tooltip ownership was retained
    /// for this frame. Identity icons and row widths remain unchanged.
    pub(crate) fn paint_blocking_errors(&mut self, frame: &mut Frame, blocked: &HashSet<NodeId>) {
        use crate::status_icons::{NOW_COLUMN_WIDTH, OBJECTIVE_COLUMN_WIDTH};
        for (hit, label) in &self.rows {
            if hit.line != 0 || !blocked.contains(&hit.id) {
                continue;
            }
            let attention = matches!(
                self.monitoring_mode,
                crate::agent_monitoring::AgentMonitoringMode::Attention
                    | crate::agent_monitoring::AgentMonitoringMode::Custom
            );
            // Custom has no objective slot: its single slot starts right after
            // the identity column whatever the Attention projection says.
            let has_objective = self.monitoring_mode
                == crate::agent_monitoring::AgentMonitoringMode::Attention
                && self
                    .values
                    .iter()
                    .any(|value| value.node_id == hit.id && value.status[1].is_some());
            let column = if attention {
                label
                    .saturating_add(OBJECTIVE_SLOT_OFFSET)
                    .saturating_add(if has_objective {
                        OBJECTIVE_COLUMN_WIDTH as u16
                    } else {
                        0
                    })
            } else {
                label.saturating_add(NOW_SLOT_OFFSET)
            };
            let custom = self
                .layout_slots
                .as_ref()
                .and_then(|rows| rows.get(&hit.id))
                .and_then(|slots| {
                    slots
                        .iter()
                        .find(|(element, _, width)| {
                            *element == TreeRowElement::Activity && *width > 0
                        })
                        .or_else(|| {
                            slots.iter().find(|(element, _, width)| {
                                *element == TreeRowElement::Title && *width > 0
                            })
                        })
                });
            if self.layout_slots.is_some() && custom.is_none() {
                continue;
            }
            let column = custom.map_or(column, |(_, start, _)| label.saturating_add(*start as u16));
            let width = custom.map_or_else(
                || {
                    if attention && !has_objective {
                        OBJECTIVE_COLUMN_WIDTH
                    } else {
                        NOW_COLUMN_WIDTH
                    }
                },
                |(_, _, width)| (*width).min(1),
            ) as u16;
            // A hidden Activity slot still exposes blocking failures through
            // the warning painted over the first title cell.
            if let Some((TreeRowElement::Title, start, _)) = custom.copied() {
                if let Some(slots) = self
                    .layout_slots
                    .as_mut()
                    .and_then(|rows| rows.get_mut(&hit.id))
                {
                    slots.push((TreeRowElement::Activity, start, 1));
                }
            }
            if column >= self.list.right() || hit.row >= self.list.bottom() {
                continue;
            }
            frame.render_widget(
                Paragraph::new(Span::styled("⚠", Style::new().fg(Color::Yellow))),
                Rect::new(column, hit.row, width.min(self.list.right() - column), 1),
            );
        }
    }
    /// The Custom-mode Second icon cell of `node_id`'s row, when this frame
    /// reserves one: `CUSTOM_ERROR_CELL_OFFSET` cells into the widened custom
    /// status slot (see `CUSTOM_SECOND_ICON_SLOT_WIDTH`). Painting and
    /// `status_at` both use this, so the glyph and its hit target share one
    /// geometry. `None` when the mode is not Custom + Second icon, or when a
    /// custom row layout hides (or squeezes out) the Activity slot.
    fn second_error_column(&self, node_id: NodeId, label: u16) -> Option<u16> {
        if self.monitoring_mode != crate::agent_monitoring::AgentMonitoringMode::Custom
            || self.blocking_error_display != crate::config::BlockingErrorDisplay::SecondIcon
        {
            return None;
        }
        let start = match &self.layout_slots {
            Some(rows) => {
                let (_, start, _) = rows.get(&node_id)?.iter().find(|(element, _, width)| {
                    *element == TreeRowElement::Activity && *width > CUSTOM_ERROR_CELL_OFFSET
                })?;
                u16::try_from(*start).unwrap_or(u16::MAX)
            }
            // Custom has no objective slot, so the custom icon starts right
            // after the identity column.
            None => OBJECTIVE_SLOT_OFFSET,
        };
        Some(
            label
                .saturating_add(start)
                .saturating_add(CUSTOM_ERROR_CELL_OFFSET as u16),
        )
    }
    /// Custom mode + Second icon: paints the warning glyph into each
    /// blocked pane's reserved error cell, leaving the rule-chosen icon
    /// untouched. Returns the blocked panes that have no such cell this
    /// frame (Activity hidden by a custom row layout), so the caller can
    /// still show their error with the overlay instead of hiding it.
    pub(crate) fn paint_second_error_icons(
        &self,
        frame: &mut Frame,
        blocked: &HashSet<NodeId>,
        use_stable_glyphs: bool,
    ) -> HashSet<NodeId> {
        let glyph = if use_stable_glyphs { "!" } else { "⚠" };
        let mut without_cell = HashSet::new();
        for (hit, label) in &self.rows {
            if hit.line != 0 || !blocked.contains(&hit.id) {
                continue;
            }
            let Some(column) = self.second_error_column(hit.id, *label) else {
                without_cell.insert(hit.id);
                continue;
            };
            if column >= self.list.right() || hit.row >= self.list.bottom() {
                continue;
            }
            frame.render_widget(
                Paragraph::new(Span::styled(glyph, Style::new().fg(Color::Yellow))),
                Rect::new(column, hit.row, 1, 1),
            );
        }
        without_cell
    }
    pub(crate) fn cost_card_target(
        &self,
        hovered: Option<TreeNodeHit>,
    ) -> Option<(u16, &PaintedRowValues)> {
        if !self.cost_option.enabled {
            return None;
        }
        let target = hovered
            .and_then(|hit| {
                self.values
                    .iter()
                    .find(|value| value.node_id == hit.id && value.cost_card.is_some())
            })
            .or_else(|| {
                (self.cost_option.visibility == crate::cost_settings::CostVisibility::Always)
                    .then_some(self.selected_node)
                    .flatten()
                    .and_then(|id| {
                        self.values
                            .iter()
                            .find(|value| value.node_id == id && value.cost_card.is_some())
                    })
            })?;
        let row = self
            .rows
            .iter()
            .find(|(hit, _)| hit.id == target.node_id && hit.line == 0)?
            .0
            .row;
        Some((row, target))
    }
    pub(crate) fn status_tooltip(
        &self,
        node_id: NodeId,
        slot: crate::status_icons::StatusSlot,
    ) -> Option<&crate::status_icons::TooltipContent> {
        let index = match slot {
            crate::status_icons::StatusSlot::Identity => 0,
            crate::status_icons::StatusSlot::Objective => 1,
            crate::status_icons::StatusSlot::Now => 2,
        };
        self.values
            .iter()
            .find(|values| values.node_id == node_id)?
            .status[index]
            .as_ref()
    }
    pub(crate) fn worktree_tooltip(
        &self,
        node_id: NodeId,
    ) -> Option<&crate::status_icons::TooltipContent> {
        self.values
            .iter()
            .find(|values| values.node_id == node_id)?
            .worktree
            .as_ref()
    }
    pub(crate) fn retain_metadata(
        &mut self,
        hold: Option<std::sync::Arc<ilium_execution::StorageAdmission>>,
    ) {
        self._metadata = hold;
    }
    pub(crate) fn toolbar_at(
        &self,
        position: Position,
        layout: &crate::tree_toolbar_layout::TreeToolbarLayout,
    ) -> Option<TreeToolbarAction> {
        self.toolbar.then_some(())?;
        configured_toolbar_action_at(self.area, position, layout)
    }
    pub(crate) fn node_at(&self, position: Position) -> Option<TreeNodeHit> {
        self.list.contains(position).then_some(())?;
        self.rows
            .iter()
            .find(|(hit, _)| hit.row == position.y)
            .map(|(hit, _)| *hit)
    }
    pub(crate) fn status_at(
        &self,
        position: Position,
    ) -> Option<(NodeId, crate::status_icons::StatusSlot, Position)> {
        use crate::status_icons::{StatusSlot, NOW_COLUMN_WIDTH, OBJECTIVE_COLUMN_WIDTH};
        let hit = self.node_at(position)?;
        if hit.line != 0 {
            return None;
        }
        let label = self.rows.iter().find(|(row, _)| row.row == position.y)?.1;
        // Custom mode's Second icon cell carries the error tooltip in the
        // otherwise unused Objective slot (Custom never shows an objective
        // icon); the rest of the custom slot keeps the winning-rule tooltip.
        if let Some(column) = self.second_error_column(hit.id, label) {
            let has_error = self
                .values
                .iter()
                .any(|value| value.node_id == hit.id && value.status[1].is_some());
            if has_error && position.x == column {
                return Some((
                    hit.id,
                    StatusSlot::Objective,
                    Position::new(column, position.y),
                ));
            }
        }
        if let Some(layout) = &self.layout_slots {
            let slots = layout.get(&hit.id)?;
            for &(element, start, width) in slots {
                let slot = match element {
                    TreeRowElement::Identity => StatusSlot::Identity,
                    TreeRowElement::Objective => StatusSlot::Objective,
                    TreeRowElement::Activity => StatusSlot::Now,
                    TreeRowElement::Title => continue,
                };
                let column = label.saturating_add(start as u16);
                if (column..column.saturating_add(width as u16)).contains(&position.x) {
                    return Some((hit.id, slot, Position::new(column, position.y)));
                }
            }
            return None;
        }
        let objective = label.saturating_add(OBJECTIVE_SLOT_OFFSET);
        // Custom renders exactly one status slot per pane row, regardless of
        // what the Attention projection would have shown for the same pane.
        if self.monitoring_mode == crate::agent_monitoring::AgentMonitoringMode::Custom {
            if (label..objective).contains(&position.x) {
                return Some((
                    hit.id,
                    StatusSlot::Identity,
                    Position::new(label, position.y),
                ));
            }
            let has_now = self
                .values
                .iter()
                .any(|value| value.node_id == hit.id && value.status[2].is_some());
            let slot_end = objective.saturating_add(OBJECTIVE_COLUMN_WIDTH as u16);
            if has_now && (objective..slot_end).contains(&position.x) {
                return Some((
                    hit.id,
                    StatusSlot::Now,
                    Position::new(objective, position.y),
                ));
            }
            return None;
        }
        // Attention uses one shared status column. Tooltip ownership still
        // follows the selected signal, rather than its former column.
        if self.monitoring_mode == crate::agent_monitoring::AgentMonitoringMode::Attention {
            if (label..objective).contains(&position.x) {
                return Some((
                    hit.id,
                    StatusSlot::Identity,
                    Position::new(label, position.y),
                ));
            }
            let values = self.values.iter().find(|value| value.node_id == hit.id)?;
            let has_objective = values.status[1].is_some();
            let has_now = values.status[2].is_some();
            let now = objective
                + if has_objective {
                    OBJECTIVE_COLUMN_WIDTH as u16
                } else {
                    0
                };
            if has_objective && (objective..now).contains(&position.x) {
                return Some((
                    hit.id,
                    StatusSlot::Objective,
                    Position::new(objective, position.y),
                ));
            }
            let now_width = if has_objective {
                NOW_COLUMN_WIDTH
            } else {
                OBJECTIVE_COLUMN_WIDTH
            };
            if has_now && (now..now + now_width as u16).contains(&position.x) {
                return Some((hit.id, StatusSlot::Now, Position::new(now, position.y)));
            }
            return None;
        }
        let now = label.saturating_add(NOW_SLOT_OFFSET);
        let (slot, column) = if (label..objective).contains(&position.x) {
            (StatusSlot::Identity, label)
        } else if (objective..objective.saturating_add(OBJECTIVE_COLUMN_WIDTH as u16))
            .contains(&position.x)
        {
            (StatusSlot::Objective, objective)
        } else if (now..now.saturating_add(NOW_COLUMN_WIDTH as u16)).contains(&position.x) {
            (StatusSlot::Now, now)
        } else {
            return None;
        };
        Some((hit.id, slot, Position::new(column, position.y)))
    }
    pub(crate) fn action_at(&self, position: Position) -> Option<(TreeNodeHit, TreeRowAction)> {
        let (hit, strip, actions) = self.action?;
        if position.y != hit.row {
            return None;
        }
        Some((hit, strip.action_at(position, actions)?))
    }
}

/// Hover-only rendering state supplied by `App`; grouping it keeps the tree
/// renderer's contract compact as additional hover affordances are added.
#[derive(Debug, Clone, Copy, Default)]
pub struct TreeHoverState {
    pub node: Option<TreeNodeHit>,
    pub toolbar_hovered: bool,
    /// Whether the optional rename and one-step move buttons should appear
    /// alongside the universally available row actions.
    pub show_management_actions: bool,
    /// The exact button under the pointer, if any -- distinct from
    /// `toolbar_hovered` because the pointer can sit in the toolbar strip's
    /// dead space (past the last button) without targeting one.
    pub toolbar_action: Option<TreeToolbarAction>,
    /// Bit set (see `TreeToolbarAction::pending_bit`) of buttons whose accepted
    /// click is still waiting for the server; they draw a spinner.
    pub pending_toolbar: u16,
}

/// All transient presentation state for one tree render. Grouping it keeps
/// the renderer's stable tree/state inputs distinct from redraw-only UI data.
pub struct TreeRenderOptions<'a> {
    pub visibility: Option<&'a HashSet<NodeId>>,
    pub toolbar_layout: &'a crate::tree_toolbar_layout::TreeToolbarLayout,
    pub custom_toolbar_profiles: Option<&'a [ilium_core::custom_agent::CustomAgentProfile]>,
    pub custom_toolbar_selected: Option<&'a str>,
    pub custom_toolbar_pending: Option<&'a HashSet<String>>,
    pub custom_agent_labels: Option<&'a HashMap<NodeId, (String, String)>>,
    pub focused: bool,
    pub elapsed_ms: u128,
    /// Real animation-clock offset even when decorative motion is disabled.
    /// Activity-window expiry must not freeze merely because its glyph does.
    pub terminal_activity_elapsed_ms: u128,
    /// Wall-clock time for durable countdowns and observation freshness.
    pub current_unix_millis: u64,
    /// The live renderer supplies evidence; geometry-only builders can omit it.
    pub detection_evidence: Option<&'a HashMap<NodeId, ilium_ipc::PaneDetectionEvidence>>,
    pub project_name: Option<&'a str>,
    pub project_icon: Option<&'a str>,
    pub is_project_name_loading: bool,
    /// Terminal panes currently awaiting `session_naming::infer_pane_title`
    /// (see `App::titles_loading`) -- their name renders as the shared
    /// braille spinner instead, same visual language as `is_project_name_loading`.
    pub titles_loading: &'a HashSet<NodeId>,
    /// Node id -> `elapsed_ms`-relative offset (ms) at which this client
    /// finished sliding into place -- see `App::recently_created`.
    pub recently_created: &'a HashMap<NodeId, u128>,
    pub terminal_activity: &'a TerminalActivityTracker,
    /// Currently viewed pane. Its activity is visible rather than unread even
    /// before the server receives the end-of-focus checkpoint.
    pub focused_pane_id: Option<NodeId>,
    /// Client-only structural transition state. It may temporarily supply the
    /// previous snapshot for exit rendering while `tree` remains authoritative.
    pub transitions: &'a TreeTransitions,
    /// Resolved user-global presentation settings for detected agent types.
    pub agent_identifiers: &'a AgentIdentifierSettings,
    /// Session model evidence currently eligible for model-specific glyphs.
    pub agent_models: &'a HashMap<NodeId, String>,
    pub icons: &'a IconSettings,
    pub row_layout: &'a TreeRowLayout,
    /// Live status is ephemeral; static workspace provenance stays in core.
    pub workspace_git_statuses: &'a HashMap<NodeId, WorkspaceGitStatus>,
    pub show_worktree_branch_line: bool,
    pub tree_order: TreeOrder,
    pub show_project_separators: bool,
    pub sidebar_density: SidebarDensity,
    /// An explicit opt-in for stable text symbols on default status and row
    /// action icons. Custom configured glyphs are never replaced.
    pub use_stable_glyphs: bool,
    pub agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode,
    pub attention_progress_reports: bool,
    pub custom_status_rules: Option<&'a ilium_core::status_rule_expression::StatusRules>,
    pub screen_observations: Option<&'a crate::status_screen_observations::ScreenObservations>,
    pub screen_pane_id: Option<NodeId>,
    pub icon_motion: crate::config::MotionLevel,
    pub attention_running_indicator: crate::agent_monitoring::AttentionRunningIndicator,
    /// Whether persisted LLM-suggested title icons should be rendered.
    pub show_inferred_title_icons: bool,
    /// Agent-spend indicators; `None` draws none (previews, tests).
    pub cost: Option<&'a crate::cost_tracker::CostOverlay>,
    pub hover: TreeHoverState,
    /// Live pane runtimes (see `App::panes`), keyed by pane id. Used only to
    /// look up each open editor pane's backing file path on demand while
    /// building tree rows -- borrowed directly rather than pre-copied into a
    /// `NodeId -> PathBuf` map, since that map would need rebuilding from
    /// scratch every single redraw for no reason (the pane-id -> path
    /// mapping only actually changes on editor open/close/Save-As). A
    /// restructure's title is now a genuinely descriptive title distinct
    /// from an editor's filename (unlike a plain rename/automatic titler,
    /// which historically left an editor's `Node::name` equal to its
    /// filename) -- see `pane_label`'s Editor arms for how the two are
    /// composed.
    pub sidebar_files: &'a crate::filesystem::sidebar::SidebarSnapshot,
    pub chatroom_projects: &'a HashSet<NodeId>,
    pub resources: Option<&'a crate::resource_queue::ResourceUi>,
    pub panes: &'a HashMap<NodeId, crate::app::PaneRuntime>,
    pub frozen_panes: &'a HashSet<NodeId>,
    /// Retained blocking-error facts for the custom status rules; `None`
    /// leaves the `blocking-error` and `session-error` conditions unknown
    /// (geometry-only builders, previews, tests).
    pub blocking_errors: Option<&'a crate::blocking_errors::BlockingErrorFacts>,
    /// The tree cursor and on-screen terminals for the custom status rules;
    /// `None` leaves `pane-selected` and `pane-visible` unknown.
    pub(crate) pane_view: Option<crate::custom_status_live::PaneViewFacts>,
}

/// One frame owns both composed spans and the geometry retained for hit testing.
struct RowLayoutBuild<'a> {
    settings: &'a TreeRowLayout,
    slots: RefCell<TreeRowSlots>,
    reserved: HashMap<NodeId, usize>,
}
fn status_widths(context: &TreeItemBuildContext<'_>) -> (usize, usize) {
    use crate::agent_monitoring::AgentMonitoringMode;
    use crate::status_icons::{NOW_COLUMN_WIDTH, OBJECTIVE_COLUMN_WIDTH};
    match context.agent_monitoring_mode {
        AgentMonitoringMode::Normal => (OBJECTIVE_COLUMN_WIDTH, NOW_COLUMN_WIDTH),
        AgentMonitoringMode::Attention => (0, OBJECTIVE_COLUMN_WIDTH),
        AgentMonitoringMode::Custom => {
            let second_icon = context.blocking_errors.is_some_and(|errors| {
                errors.custom_display == crate::config::BlockingErrorDisplay::SecondIcon
            });
            (
                0,
                if second_icon {
                    CUSTOM_SECOND_ICON_SLOT_WIDTH
                } else {
                    OBJECTIVE_COLUMN_WIDTH
                },
            )
        }
    }
}

fn layout_tree_row(
    mut label: Line<'static>,
    node_id: NodeId,
    depth: usize,
    context: &TreeItemBuildContext<'_>,
) -> Line<'static> {
    // An empty folder or group gets the same status budget as a pane,
    // including the optional blocking-error cell in custom mode.
    if label.spans.len() == 4
        && label.spans[1].content.trim().is_empty()
        && label.spans[2].content.trim().is_empty()
    {
        let (objective, activity) = status_widths(context);
        if label.spans[1].width() != objective || label.spans[2].width() != activity {
            label.spans[1] = Span::raw(" ".repeat(objective));
            label.spans[2] = Span::raw(" ".repeat(activity));
        }
    }
    let Some(layout) = context
        .layout
        .filter(|layout| !layout.settings.is_default())
    else {
        return label;
    };
    let padding = match context.sidebar_density {
        SidebarDensity::Compact => 0,
        SidebarDensity::Standard => 1,
        SidebarDensity::Comfortable => 2,
    };
    let width = usize::from(context.panel_width).saturating_sub(
        2 + depth
            + usize::from(TREE_EXPAND_SYMBOL_WIDTH)
            + padding
            + layout.reserved.get(&node_id).copied().unwrap_or(1),
    );
    let [identity, objective, activity, title] = label.spans.as_slice() else {
        return label;
    };
    // Preserve blank slots in reordered layouts. Otherwise every activity
    // transition moves the title and its mouse targets by several cells.
    let placements =
        layout
            .settings
            .placements(identity.width(), objective.width(), activity.width(), width);
    layout.slots.borrow_mut().insert(node_id, placements);
    let mut composed = layout.settings.compose(
        identity.clone(),
        objective.clone(),
        activity.clone(),
        title.clone(),
        width,
    );
    composed.style = label.style;
    composed
}

/// Shared immutable inputs for one recursive item-tree build. Keeping these
/// together prevents each new presentation concern from widening every
/// recursive helper's signature independently.
#[derive(Clone, Copy)]
struct TreeItemBuildContext<'a> {
    /// `Some` builds a render skeleton: every pane row becomes a blank
    /// placeholder of exactly its composed height and its identifier path is
    /// recorded here, so `render` composes real labels only for the rows the
    /// widget will draw. `None` composes every pane label.
    pane_placeholders: Option<&'a RefCell<HashSet<Vec<NodeId>>>>,
    visibility: Option<&'a HashSet<NodeId>>,
    custom_agent_labels: Option<&'a HashMap<NodeId, (String, String)>>,
    layout: Option<&'a RowLayoutBuild<'a>>,
    elapsed_ms: u128,
    terminal_activity_elapsed_ms: u128,
    current_unix_millis: u64,
    detection_evidence: Option<&'a HashMap<NodeId, ilium_ipc::PaneDetectionEvidence>>,
    titles_loading: &'a HashSet<NodeId>,
    recently_created: &'a HashMap<NodeId, u128>,
    terminal_activity: &'a TerminalActivityTracker,
    focused_pane_id: Option<NodeId>,
    agent_identifiers: &'a AgentIdentifierSettings,
    agent_models: &'a HashMap<NodeId, String>,
    icons: &'a IconSettings,
    workspace_git_statuses: &'a HashMap<NodeId, WorkspaceGitStatus>,
    show_worktree_branch_line: bool,
    tree_order: TreeOrder,
    /// Per-node spend that `TreeOrder::CostDescending` sorts by.
    cost_ranks: &'a HashMap<NodeId, f64>,
    /// Spend details for the custom status-rule cost condition.
    cost: Option<&'a crate::cost_tracker::CostOverlay>,
    sidebar_density: SidebarDensity,
    use_stable_glyphs: bool,
    agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode,
    attention_progress_reports: bool,
    custom_status_rules: Option<&'a ilium_core::status_rule_expression::StatusRules>,
    screen_observations: Option<&'a crate::status_screen_observations::ScreenObservations>,
    screen_pane_id: Option<NodeId>,
    icon_motion: crate::config::MotionLevel,
    attention_running_indicator: crate::agent_monitoring::AttentionRunningIndicator,
    show_inferred_title_icons: bool,
    panel_width: u16,
    /// Full widget identifier paths that users have expanded. Folder nodes
    /// are materialized only along these paths, so a large unopened subtree
    /// never becomes render work merely because another row animates.
    opened_paths: &'a HashSet<Vec<NodeId>>,
    sidebar_files: &'a crate::filesystem::sidebar::SidebarSnapshot,
    chatroom_projects: &'a HashSet<NodeId>,
    resources: Option<&'a crate::resource_queue::ResourceUi>,
    panes: &'a HashMap<NodeId, crate::app::PaneRuntime>,
    frozen_panes: &'a HashSet<NodeId>,
    blocking_errors: Option<&'a crate::blocking_errors::BlockingErrorFacts>,
    pane_view: Option<crate::custom_status_live::PaneViewFacts>,
}

#[cfg(test)]
thread_local! {
    /// Test-only switch that composes every pane label, so benchmarks and
    /// equivalence tests can compare window composition with the full build
    /// inside one binary.
    static COMPOSE_ALL_PANE_LABELS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only: compose every pane label (the pre-window-composition
/// behaviour) on this thread while `enabled`.
#[cfg(test)]
pub(crate) fn set_compose_all_pane_labels(enabled: bool) {
    COMPOSE_ALL_PANE_LABELS.with(|flag| flag.set(enabled));
}

fn compose_all_pane_labels() -> bool {
    #[cfg(test)]
    {
        COMPOSE_ALL_PANE_LABELS.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Builds the items for one render, composing pane labels only for the rows
/// the widget will draw (P09). The tree is first built as a skeleton whose
/// pane rows are blank placeholders of their exact composed height, so the
/// widget's flattening, separators and fitting policy predict the drawn
/// window exactly; the placeholders inside that window are then replaced by
/// fully composed rows. Drawn pane rows reuse last frame's label through the
/// value-keyed row cache (P07, `tree_row_cache`). Returns the placeholder paths left uncomposed, which the caller
/// verifies the widget never drew.
fn compose_render_items(
    tree: &Tree,
    state: &TreeState<NodeId>,
    context: TreeItemBuildContext<'_>,
    list: Rect,
    subtree_separators: bool,
) -> (Vec<TreeItem<'static, NodeId>>, HashSet<Vec<NodeId>>) {
    if compose_all_pane_labels() {
        return (build_tree_items(tree, context), HashSet::new());
    }
    let placeholders = RefCell::new(HashSet::new());
    let mut items = build_tree_items(
        tree,
        TreeItemBuildContext {
            pane_placeholders: Some(&placeholders),
            ..context
        },
    );
    let mut placeholders = placeholders.into_inner();
    if placeholders.is_empty() {
        return (items, placeholders);
    }
    let window = state.next_render_window(&items, usize::from(list.height), subtree_separators);
    with_pane_row_cache(|mut row_cache| {
        if let Some(cache) = row_cache.as_deref_mut() {
            cache.begin_frame(context.icons, row_cache_flags(&context));
        }
        for path in window {
            if !placeholders.remove(&path) {
                continue;
            }
            let Some(node) = path.last().and_then(|id| tree.get(*id)) else {
                continue;
            };
            if let Some(slot) = item_at_path_mut(&mut items, &path) {
                *slot = build_item_with(tree, node, &context, &path, row_cache.as_deref_mut());
            }
        }
        if let Some(cache) = row_cache {
            cache.end_frame();
        }
    });
    (items, placeholders)
}

/// The frame-wide settings every cached pane label depends on.
fn row_cache_flags(context: &TreeItemBuildContext<'_>) -> RowCacheFlags {
    RowCacheFlags {
        agent_identifiers: *context.agent_identifiers,
        use_stable_glyphs: context.use_stable_glyphs,
        agent_monitoring_mode: context.agent_monitoring_mode,
        attention_progress_reports: context.attention_progress_reports,
        attention_running_indicator: context.attention_running_indicator,
        show_inferred_title_icons: context.show_inferred_title_icons,
        custom_second_icon: context.agent_monitoring_mode
            == crate::agent_monitoring::AgentMonitoringMode::Custom
            && context.blocking_errors.is_some_and(|errors| {
                errors.custom_display == crate::config::BlockingErrorDisplay::SecondIcon
            }),
    }
}

/// The item at a full widget identifier path.
fn item_at_path_mut<'items>(
    items: &'items mut [TreeItem<'static, NodeId>],
    path: &[NodeId],
) -> Option<&'items mut TreeItem<'static, NodeId>> {
    let (first, rest) = path.split_first()?;
    let mut item = items.iter_mut().find(|item| item.identifier() == first)?;
    for id in rest {
        let index = item
            .children()
            .iter()
            .position(|child| child.identifier() == id)?;
        item = item.child_mut(index)?;
    }
    Some(item)
}

/// Whether a pane row carries the second, worktree-branch line. Shared by the
/// composed row and its skeleton placeholder so both have the same height.
fn shows_worktree_branch_line(
    tree: &Tree,
    node_id: NodeId,
    has_workspace: bool,
    context: &TreeItemBuildContext<'_>,
) -> bool {
    has_workspace
        && context.show_worktree_branch_line
        && tree
            .worktree_container_for_node(node_id)
            .is_none_or(|parent| is_compact_worktree(tree, parent))
}

/// Builds the full recursive `TreeItem` tree from the root group's
/// children (the root group itself is never shown as a node -- its
/// children are ilium's top-level groups/panes). `elapsed_ms` drives the
/// Working spinner, WaitingBackground clock, and Done pulse animations.
/// `panel_width` is the tree panel's current outer `Rect` width, used to
/// pick each pane's short- vs long-form title -- see `display_title`.
fn build_tree_items(
    tree: &Tree,
    context: TreeItemBuildContext<'_>,
) -> Vec<TreeItem<'static, NodeId>> {
    build_children(tree, ROOT_ID, &context, &[])
}

/// Returns the authoritative tree-node ids in the exact order currently
/// visible in the sidebar. Virtual filesystem descendants are deliberately
/// omitted: they cannot be closed through IPC and never survive the removal
/// of their owning [`NodeKind::Folder`] as independent tree nodes.
#[cfg(test)]
pub(crate) fn visible_tree_node_ids(
    tree: &Tree,
    state: &TreeState<NodeId>,
    tree_order: TreeOrder,
) -> Vec<NodeId> {
    visible_tree_node_ids_ranked(tree, state, tree_order, &HashMap::new())
}

/// [`visible_tree_node_ids`] under `CostDescending`, which needs the spend
/// that orders each level.
pub(crate) fn visible_tree_node_ids_ranked(
    tree: &Tree,
    state: &TreeState<NodeId>,
    tree_order: TreeOrder,
    cost_ranks: &HashMap<NodeId, f64>,
) -> Vec<NodeId> {
    let mut visible_node_ids = Vec::with_capacity(tree.all_ids().count());
    collect_visible_tree_node_ids(
        tree,
        ROOT_ID,
        state.opened(),
        tree_order,
        cost_ranks,
        &mut Vec::new(),
        &mut visible_node_ids,
    );
    visible_node_ids
}

/// Walks only authoritative nodes along currently expanded paths. Virtual
/// folder/chatroom rows are not durable nodes and therefore never enter this
/// result; constructing their labels or reading directories would be wasted
/// work for close/restructure operations that only consume real [`NodeId`]s.
fn collect_visible_tree_node_ids(
    tree: &Tree,
    parent: NodeId,
    opened_paths: &HashSet<Vec<NodeId>>,
    tree_order: TreeOrder,
    cost_ranks: &HashMap<NodeId, f64>,
    identifier_path: &mut Vec<NodeId>,
    visible_node_ids: &mut Vec<NodeId>,
) {
    for child_id in tree_ordering::ordered_children_ranked(tree, parent, tree_order, cost_ranks)
        .iter()
        .copied()
    {
        let Some(node) = tree.get(child_id) else {
            continue;
        };
        if is_compact_worktree(tree, child_id) {
            collect_visible_tree_node_ids(
                tree,
                child_id,
                opened_paths,
                tree_order,
                cost_ranks,
                identifier_path,
                visible_node_ids,
            );
            continue;
        }
        identifier_path.push(child_id);
        visible_node_ids.push(child_id);
        if matches!(node.kind, NodeKind::Container(_)) && opened_paths.contains(identifier_path) {
            collect_visible_tree_node_ids(
                tree,
                child_id,
                opened_paths,
                tree_order,
                cost_ranks,
                identifier_path,
                visible_node_ids,
            );
        }
        identifier_path.pop();
    }
}

/// A sole worktree member keeps the compact agent-plus-branch presentation.
/// This projection never changes authoritative membership.
pub(crate) fn is_compact_worktree(tree: &Tree, id: NodeId) -> bool {
    tree.get(id).is_some_and(Node::is_worktree)
        && tree
            .children_of(id)
            .is_ok_and(|children| children.len() == 1)
}

/// Recursively builds `TreeItem`s for every child of `parent`.
fn build_children(
    tree: &Tree,
    parent: NodeId,
    context: &TreeItemBuildContext<'_>,
    ancestor_path: &[NodeId],
) -> Vec<TreeItem<'static, NodeId>> {
    let children = tree_ordering::ordered_children_ranked(
        tree,
        parent,
        context.tree_order,
        context.cost_ranks,
    );
    let preceding_project_ids = if parent == ROOT_ID {
        let project_ids = children
            .iter()
            .copied()
            .filter(|child_id| {
                tree.get(*child_id).is_some_and(|node| {
                    matches!(
                        &node.kind,
                        NodeKind::Container(container)
                            if matches!(&container.kind, ContainerKind::Project { .. })
                    )
                })
            })
            .collect::<Vec<_>>();
        project_ids
            .iter()
            .take(project_ids.len().saturating_sub(1))
            .copied()
            .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    let mut items = Vec::with_capacity(children.len());
    let mut identifier_path = Vec::with_capacity(ancestor_path.len().saturating_add(1));
    identifier_path.extend_from_slice(ancestor_path);
    for child_id in children.iter().copied() {
        if context
            .visibility
            .is_some_and(|visible| !visible.contains(&child_id))
        {
            continue;
        }
        if context.resources.is_some_and(|resources| resources.grouping && !tree.get(parent).is_some_and(Node::is_split_view) && resources.rows.targets.values().any(|target|matches!(target,crate::resource_queue::ResourceRowTarget::Participant{pane_id:Some(pane),..} if *pane==child_id))) { continue; }
        if is_compact_worktree(tree, child_id) {
            items.extend(build_children(tree, child_id, context, ancestor_path));
            continue;
        }
        identifier_path.push(child_id);
        if let Some(node) = tree.get(child_id) {
            let mut item = build_item(tree, node, context, &identifier_path);
            if preceding_project_ids.contains(&child_id) {
                item = item.separator_after_subtree();
            }
            items.push(item);
        }
        identifier_path.pop();
    }
    items
}

/// Unlabeled stand-ins for a collapsed container's direct children.
fn collapsed_placeholder_children(
    tree: &Tree,
    parent: NodeId,
    visibility: Option<&HashSet<NodeId>>,
) -> Vec<TreeItem<'static, NodeId>> {
    tree.children_of(parent)
        .map(|children| {
            children
                .iter()
                .filter(|child_id| visibility.is_none_or(|visible| visible.contains(*child_id)))
                .map(|child_id| {
                    let displayed = if is_compact_worktree(tree, *child_id) {
                        tree.children_of(*child_id)
                            .ok()
                            .and_then(|children| children.first())
                            .copied()
                            .unwrap_or(*child_id)
                    } else {
                        *child_id
                    };
                    TreeItem::new_leaf(displayed, "")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Builds one `TreeItem` (recursing into children for a Group).
fn build_item(
    tree: &Tree,
    node: &Node,
    context: &TreeItemBuildContext<'_>,
    identifier_path: &[NodeId],
) -> TreeItem<'static, NodeId> {
    build_item_with(tree, node, context, identifier_path, None)
}

/// [`build_item`] that reuses and refreshes `row_cache` for a pane row's
/// label (P07). Only the live render's drawn window passes a cache.
fn build_item_with(
    tree: &Tree,
    node: &Node,
    context: &TreeItemBuildContext<'_>,
    identifier_path: &[NodeId],
    row_cache: Option<&mut PaneRowCache>,
) -> TreeItem<'static, NodeId> {
    let flash_on = should_flash(node.id, context.recently_created, context.elapsed_ms);
    match &node.kind {
        NodeKind::Container(container) => {
            // A collapsed container never shows its subtree, so building every
            // descendant's label each frame made sidebar cost proportional to
            // all panes instead of the visible rows. One unlabeled leaf per
            // direct child keeps the expand marker and identifiers; opening the
            // container rebuilds the real rows on the next frame.
            let mut children = if context.opened_paths.contains(identifier_path) {
                build_children(tree, node.id, context, identifier_path)
            } else {
                collapsed_placeholder_children(tree, node.id, context.visibility)
            };
            if let ContainerKind::Project { .. } = &container.kind {
                if let Some(resources) = context.resources {
                    if let Some(catalog) = &resources.catalog {
                        if resources.grouping {
                            let grouped = crate::resource_queue::tree::grouped_local_panes(
                                &resources.rows,
                                tree,
                                node.id,
                            );
                            children.retain(|child| !grouped.contains(child.identifier()));
                        }
                        let (objective, activity) = status_widths(context);
                        let display = crate::resource_queue::tree::ResourceDisplay {
                            icons: context.icons,
                            stable: context.use_stable_glyphs,
                            stale: resources.visible_observation_error().is_some(),
                            width: usize::from(context.panel_width).saturating_sub(
                                3 + identifier_path.len() + usize::from(TREE_EXPAND_SYMBOL_WIDTH),
                            ),
                            indent: match context.sidebar_density {
                                SidebarDensity::Compact => 0,
                                SidebarDensity::Standard => 1,
                                SidebarDensity::Comfortable => 2,
                            },
                            title_offset: NODE_ICON_COLUMN_WIDTH + objective + activity,
                        };
                        let mut resource_items = resources.rows.items(
                            node.id,
                            catalog,
                            resources.grouping,
                            &display,
                            context.visibility,
                        );
                        for resource_item in &mut resource_items {
                            for index in 0..resource_item.children().len() {
                                let Some(child) = resource_item.child_mut(index) else {
                                    continue;
                                };
                                let id = *child.identifier();
                                if let Some(
                                    crate::resource_queue::ResourceRowTarget::Participant {
                                        pane_id: Some(pane_id),
                                        ..
                                    },
                                ) = resources.rows.targets.get(&id)
                                {
                                    if let Some(pane) = tree.get(*pane_id) {
                                        let position = resources.rows.positions.get(&id).copied();
                                        let prefix = display.participant_prefix(position);
                                        // Participant rows carry synthetic identifiers
                                        // and a prefix, so they are always composed.
                                        let composed = TreeItemBuildContext {
                                            pane_placeholders: None,
                                            ..*context
                                        };
                                        *child = build_item(tree, pane, &composed, identifier_path)
                                            .with_identifier(id)
                                            .with_prefix(prefix);
                                    }
                                }
                            }
                        }
                        resource_items.append(&mut children);
                        children = resource_items;
                    }
                }
                if context.chatroom_projects.contains(&node.id) {
                    children.insert(
                        0,
                        TreeItem::new_leaf(
                            chatroom_node_id(node.id),
                            apply_sidebar_density(
                                layout_tree_row(
                                    node_label(
                                        Span::styled("💬", Style::new().fg(Color::Cyan)),
                                        None,
                                        Span::styled("Chatroom", Style::new().fg(Color::Cyan)),
                                    ),
                                    chatroom_node_id(node.id),
                                    identifier_path.len(),
                                    context,
                                ),
                                context.sidebar_density,
                            ),
                        ),
                    );
                }
            }
            let icon = match &container.kind {
                ContainerKind::Project { .. } => context.icons.glyph(IconTarget::Project),
                ContainerKind::Group => context.icons.glyph(IconTarget::Group),
                ContainerKind::Worktree { .. } => context.icons.glyph(IconTarget::WorktreeBranch),
                ContainerKind::SplitView {
                    orientation: ilium_core::SplitOrientation::Vertical,
                } => context.icons.glyph(IconTarget::SplitVertical),
                ContainerKind::SplitView {
                    orientation: ilium_core::SplitOrientation::Horizontal,
                } => context.icons.glyph(IconTarget::SplitHorizontal),
            };
            // Shared worktree rows follow the live checkout branch just as the
            // compact per-agent branch line does.
            let title = if container.is_worktree() {
                container
                    .children
                    .first()
                    .and_then(|member| {
                        tree.pane_workspace(*member).map(|workspace| {
                            displayed_worktree_branch(
                                &workspace.branch,
                                context.workspace_git_statuses.get(member),
                            )
                        })
                    })
                    .unwrap_or(&node.name)
            } else {
                &node.name
            };
            let mut label = node_label(
                Span::raw(icon.to_string()),
                None,
                Span::raw(title_with_lock(
                    title_with_bookmark(
                        title_with_optional_icon(
                            title,
                            node.inferred_icon.as_deref(),
                            context.show_inferred_title_icons,
                        ),
                        node.is_bookmarked,
                        context.icons,
                    ),
                    container.locked_closed,
                    context.icons,
                )),
            );
            if matches!(container.kind, ContainerKind::Project { .. }) {
                if let Some(title) = label.spans.last_mut() {
                    title.style = title.style.add_modifier(Modifier::BOLD);
                }
            }
            let label = layout_tree_row(
                label,
                node.id,
                identifier_path.len().saturating_sub(1),
                context,
            );
            let label = apply_recent_pulse(label, flash_on);
            // `NodeId`s are unique across the whole `Tree` (its own
            // invariant), so they can't collide among siblings here --
            // the `Result` this returns is unreachable in practice.
            TreeItem::new(
                node.id,
                apply_sidebar_density(label, context.sidebar_density),
                children,
            )
            .expect("sibling NodeIds are always unique")
        }
        NodeKind::Pane {
            status,
            scheduled_input,
            prompt_queue,
            progress_monitors,
            workspace,
            ..
        } => {
            if let Some(placeholders) = context.pane_placeholders {
                placeholders.borrow_mut().insert(identifier_path.to_vec());
                let lines =
                    if shows_worktree_branch_line(tree, node.id, workspace.is_some(), context) {
                        2
                    } else {
                        1
                    };
                return TreeItem::new_leaf(node.id, Text::from(vec![Line::default(); lines]));
            }
            let label = pane_row_label(
                node,
                PaneRowParts {
                    status,
                    scheduled_input: scheduled_input.as_ref(),
                    prompt_queue_len: prompt_queue.len(),
                    progress: progress_monitors,
                },
                context,
                row_cache,
            );
            let default_offset = label.spans.iter().take(3).map(Span::width).sum();
            let label = layout_tree_row(
                label,
                node.id,
                identifier_path.len().saturating_sub(1),
                context,
            );
            let title_offset = context
                .layout
                .filter(|layout| !layout.settings.is_default())
                .and_then(|layout| {
                    let slots = layout.slots.borrow();
                    slots
                        .get(&node.id)?
                        .iter()
                        .find(|(element, _, _)| *element == TreeRowElement::Title)
                        .map(|(_, start, _)| *start)
                })
                .unwrap_or(default_offset);
            let title =
                apply_sidebar_density(apply_recent_pulse(label, flash_on), context.sidebar_density);
            let text = if let Some(workspace) = workspace
                .as_ref()
                .filter(|_| shows_worktree_branch_line(tree, node.id, true, context))
            {
                let live_status = context.workspace_git_statuses.get(&node.id);
                let has_attention =
                    live_status.is_some_and(|status| status.missing || status.conflicted > 0);
                Text::from(vec![
                    title,
                    apply_recent_pulse(
                        worktree_branch_line(
                            displayed_worktree_branch(&workspace.branch, live_status),
                            context.icons.glyph(IconTarget::WorktreeBranch),
                            context.panel_width,
                            identifier_path.len().saturating_sub(1),
                            context.sidebar_density,
                            has_attention,
                            title_offset,
                        ),
                        flash_on,
                    ),
                ])
            } else {
                Text::from(title)
            };
            TreeItem::new_leaf(node.id, text)
        }
        NodeKind::Folder {
            path,
            locked_closed,
            ..
        } => {
            let label = node_label(
                Span::raw(context.icons.glyph(IconTarget::Folder).to_string()),
                None,
                Span::raw(title_with_lock(
                    title_with_bookmark(
                        title_with_optional_icon(
                            &node.name,
                            node.inferred_icon.as_deref(),
                            context.show_inferred_title_icons,
                        ),
                        node.is_bookmarked,
                        context.icons,
                    ),
                    *locked_closed,
                    context.icons,
                )),
            );
            let label = layout_tree_row(
                label,
                node.id,
                identifier_path.len().saturating_sub(1),
                context,
            );
            // The root itself is a normal tree row. Once opened, its direct
            // children are listed; each child directory recurses only after
            // *that* exact virtual path has been expanded. A locked folder
            // never shows children even if a stale widget path still thinks
            // it is open (the domain forces `expanded` false when locking,
            // but the local widget only catches up on the next snapshot).
            let children = if *locked_closed || !context.opened_paths.contains(identifier_path) {
                Vec::new()
            } else {
                folder_children(node.id, path, context, identifier_path)
            };
            TreeItem::new(
                node.id,
                apply_sidebar_density(apply_recent_pulse(label, flash_on), context.sidebar_density),
                children,
            )
            .expect("folder node ids are unique")
        }
    }
}

/// The pane fields a row label reads, borrowed from `NodeKind::Pane`.
#[derive(Clone, Copy)]
struct PaneRowParts<'a> {
    status: &'a PaneStatus,
    scheduled_input: Option<&'a ilium_core::ScheduledPaneInput>,
    prompt_queue_len: usize,
    progress: &'a [PaneProgress],
}

/// A pane row's four-span label (identity, long-term slot, right-now slot,
/// title) before row layout, density and the creation flash. With a
/// `row_cache`, the previous frame's label is reused when every input of its
/// identity, long-term slot and title is unchanged, and only the right-now
/// slot is recomputed (P07).
fn pane_row_label(
    node: &Node,
    parts: PaneRowParts<'_>,
    context: &TreeItemBuildContext<'_>,
    row_cache: Option<&mut PaneRowCache>,
) -> Line<'static> {
    let PaneRowParts {
        status,
        scheduled_input,
        prompt_queue_len,
        progress,
    } = parts;
    let editor_filename = context
        .panes
        .get(&node.id)
        .and_then(|runtime| match runtime {
            crate::app::PaneRuntime::Editor(editor) => editor.path.as_deref(),
            _ => None,
        })
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy());
    let title = display_title(node, context.panel_width);
    let custom_label = context
        .custom_agent_labels
        .and_then(|labels| labels.get(&node.id));
    let resource_wait = context
        .resources
        .filter(|resources| resources.waiting(node.id))
        .map(|resources| resources.waits.contains_key(&node.id));
    let is_frozen = context.frozen_panes.contains(&node.id);
    // Custom rules read the same derived facts as the hover tooltip
    // and the rules inspector (`custom_status_live`).
    let pane_cost = context.cost.and_then(|cost| cost.details.get(&node.id));
    let client_facts = crate::custom_status_live::client_pane_facts(
        crate::custom_status_live::ClientPaneFactSources {
            node,
            status,
            frozen: is_frozen,
            session_cost_usd: pane_cost.map(|cost| cost.usd),
            context_fill: pane_cost.and_then(|cost| cost.context_fill),
            focused_pane_id: context.focused_pane_id,
            detection_evidence: context
                .detection_evidence
                .and_then(|evidence| evidence.get(&node.id)),
            current_unix_millis: context.current_unix_millis,
            blocking_error: context
                .blocking_errors
                .map(|errors| errors.pane_has_error(node.id)),
            session_error: context.blocking_errors.map(|errors| errors.session),
            view: context.pane_view,
        },
    );
    let label_context = PaneLabelContext {
        elapsed_ms: context.elapsed_ms,
        is_title_loading: context.titles_loading.contains(&node.id),
        terminal_activity_phase: context
            .terminal_activity
            .phase(node.id, context.terminal_activity_elapsed_ms),
        agent_identifiers: context.agent_identifiers,
        agent_model: context.agent_models.get(&node.id).map(String::as_str),
        icons: context.icons,
        editor_filename: editor_filename.as_deref(),
        progress,
        has_scheduled_input: scheduled_input.is_some(),
        use_stable_glyphs: context.use_stable_glyphs,
        agent_monitoring_mode: context.agent_monitoring_mode,
        attention_progress_reports: context.attention_progress_reports,
        custom_status_rules: context.custom_status_rules,
        supplementary: client_facts.supplementary,
        screen_observations: context.screen_observations,
        screen_pane_id: Some(context.screen_pane_id.unwrap_or(node.id)),
        icon_motion: context.icon_motion,
        activity_stale: client_facts.activity_stale,
        attention_running_indicator: context.attention_running_indicator,
    };
    let freshness_warning = context.agent_monitoring_mode
        != crate::agent_monitoring::AgentMonitoringMode::Custom
        && context.detection_evidence.is_some_and(|evidence| {
            crate::status_icons::detection_freshness_warning(
                status,
                evidence.get(&node.id),
                context.current_unix_millis,
            )
            .is_some()
        });
    // Custom mode + Second icon reserves the error cell on every pane
    // row (see `CUSTOM_SECOND_ICON_SLOT_WIDTH`); the glyph itself is
    // painted afterwards by `PaintedTreeRows::paint_second_error_icons`
    // so the rule-chosen icon in this span is never replaced.
    let custom_second_icon = context.agent_monitoring_mode
        == crate::agent_monitoring::AgentMonitoringMode::Custom
        && context.blocking_errors.is_some_and(|errors| {
            errors.custom_display == crate::config::BlockingErrorDisplay::SecondIcon
        });
    let compose = || -> Line<'static> {
        let display_name = if prompt_queue_len == 0 {
            title.to_string()
        } else {
            format!("{title} [Queue: {prompt_queue_len}]")
        };
        let display_name = if let Some((icon, name)) = custom_label {
            if name.is_empty() {
                format!("{icon} {display_name}")
            } else {
                format!("{icon} {name} · {display_name}")
            }
        } else {
            display_name
        };
        let display_name = if let Some(parked) = resource_wait {
            format!(
                "{} {} {display_name}",
                context
                    .icons
                    .glyph_for_display(IconTarget::ResourceQueued, context.use_stable_glyphs),
                if parked { "parked" } else { "queued" }
            )
        } else {
            display_name
        };
        // A pending scheduled input's countdown is a number, so it belongs
        // in the text; the long-term slot carries its marker only when no
        // goal or task claims that slot.
        let display_name = match scheduled_input {
            Some(scheduled_input) => format!(
                "{} {display_name}",
                human_readable_countdown(
                    scheduled_input
                        .execute_at_unix_millis
                        .saturating_sub(context.current_unix_millis)
                )
            ),
            None => display_name,
        };
        let display_name = title_with_bookmark(
            title_with_optional_icon(
                &display_name,
                node.inferred_icon.as_deref(),
                context.show_inferred_title_icons,
            ),
            node.is_bookmarked,
            context.icons,
        );
        let display_name = title_with_frozen_agent(display_name, is_frozen, context.icons);
        let label = pane_label_with_icons(status, &display_name, label_context);
        let label = if freshness_warning {
            // Rebuild the slots rather than overwriting cells: Attention can
            // omit the live slot, so its title must move to make room.
            let identity = label.spans[0].clone();
            let objective = label.spans[1].clone();
            let now = Span::styled("⚠", Style::new().fg(Color::Yellow));
            let text = label.spans[3].clone();
            if context.agent_monitoring_mode
                == crate::agent_monitoring::AgentMonitoringMode::Attention
            {
                attention_row_label(identity, objective, now, text)
            } else {
                status_row_label(identity, objective, now, text)
            }
        } else {
            label
        };
        let label = if custom_second_icon {
            let mut label = label;
            if let Some(custom) = label.spans.get_mut(2) {
                *custom = fixed_width_icon_span(custom.clone(), CUSTOM_SECOND_ICON_SLOT_WIDTH);
            }
            label
        } else {
            label
        };
        let mut label = apply_unread_title_bold(
            label,
            should_apply_unread_title_bold(
                status,
                node.has_activity_since_focus(),
                context.focused_pane_id == Some(node.id),
            ),
        );
        if is_frozen {
            if let Some(title) = label.spans.get_mut(3) {
                title.style = title.style.fg(Color::DarkGray);
            }
        }
        label
    };
    let Some(cache) = row_cache else {
        return compose();
    };
    let activity = pane_activity_slot(
        status,
        &label_context,
        freshness_warning,
        custom_second_icon,
    );
    let key = PaneRowKey {
        scalars: PaneRowScalars {
            is_bookmarked: node.is_bookmarked,
            has_activity_since_focus: node.has_activity_since_focus(),
            is_focused: context.focused_pane_id == Some(node.id),
            prompt_queue_len,
            countdown_seconds: scheduled_input.map(|scheduled_input| {
                scheduled_input
                    .execute_at_unix_millis
                    .saturating_sub(context.current_unix_millis)
                    .saturating_add(999)
                    / 1000
            }),
            resource_wait,
            frozen: is_frozen,
            title_loading_frame: label_context.is_title_loading.then_some(
                (context.elapsed_ms / SPINNER_FRAME_MS) as usize % AUTO_NAMING_FRAMES.len(),
            ),
            terminal_phase: label_context.terminal_activity_phase,
            done_pulse_on: matches!(
                status,
                PaneStatus::Agent(agent) if agent.activity() == AgentActivity::Done
            )
            .then_some((context.elapsed_ms / DONE_PULSE_MS).is_multiple_of(2)),
            freshness_warning,
        },
        title,
        inferred_icon: node.inferred_icon.as_deref(),
        status,
        progress,
        editor_filename: editor_filename.as_deref(),
        custom_label: custom_label.map(|(icon, name)| (icon.as_str(), name.as_str())),
        agent_model: label_context.agent_model,
    };
    match cache.lookup(node.id, &key, activity) {
        Ok(label) => label,
        Err(activity) => {
            let label = compose();
            cache.store(node.id, &key, &label, &activity);
            label
        }
    }
}

pub(crate) fn displayed_worktree_branch<'a>(
    creation_branch: &'a str,
    live_status: Option<&'a WorkspaceGitStatus>,
) -> &'a str {
    match live_status {
        Some(status) if status.missing => creation_branch,
        Some(status) if status.detached => "detached HEAD",
        Some(status) => status.branch.as_deref().unwrap_or(creation_branch),
        None => creation_branch,
    }
}

/// Keeps inferred-icon rendering strictly opt-in while making the prefix
/// identical for short and long display-title variants.
fn title_with_optional_icon(title: &str, inferred_icon: Option<&str>, enabled: bool) -> String {
    match (enabled, inferred_icon) {
        (true, Some(icon)) => format!("{icon} {title}"),
        _ => title.to_string(),
    }
}

/// Adds the user-configured bookmark directly before a node's descriptive
/// text. Node kind, agent activity, and goal badges remain in their fixed
/// columns, so this durable marker never changes tree-row alignment.
fn title_with_bookmark(title: String, is_bookmarked: bool, icons: &IconSettings) -> String {
    if is_bookmarked {
        return format!("{} {title}", icons.glyph(IconTarget::Bookmark));
    }
    title
}

/// Marks a folder locked closed -- see `ilium_core::Tree::set_node_locked_closed`.
/// Prefixed the same way as [`title_with_bookmark`] so both markers can
/// combine without disturbing the row's fixed columns.
fn title_with_lock(title: String, locked_closed: bool, icons: &IconSettings) -> String {
    if locked_closed {
        return format!("{} {title}", icons.glyph(IconTarget::Lock));
    }
    title
}

fn title_with_frozen_agent(title: String, is_frozen: bool, icons: &IconSettings) -> String {
    if is_frozen {
        return format!("{} {title}", icons.glyph(IconTarget::FrozenAgent));
    }
    title
}

#[cfg(test)]
mod inferred_title_icon_tests {
    use super::{
        title_with_bookmark, title_with_frozen_agent, title_with_lock, title_with_optional_icon,
    };
    use crate::icon_settings::{IconSettings, IconTarget};

    #[test]
    fn inferred_title_icons_are_hidden_by_default_and_prefix_when_enabled() {
        assert_eq!(
            title_with_optional_icon("Long Agent Title", Some("🔐"), false),
            "Long Agent Title"
        );
        assert_eq!(
            title_with_optional_icon("Short Title", Some("🔐"), true),
            "🔐 Short Title"
        );
    }

    #[test]
    fn bookmarked_titles_use_the_configured_glyph_immediately_before_text() {
        let mut icons = IconSettings::default();
        icons.set(IconTarget::Bookmark, "🔖".to_string());

        assert_eq!(
            title_with_bookmark("Build the tree".to_string(), true, &icons),
            "🔖 Build the tree"
        );
        assert_eq!(
            title_with_bookmark("Build the tree".to_string(), false, &icons),
            "Build the tree"
        );
    }

    #[test]
    fn locked_folder_titles_use_the_configured_lock_glyph_immediately_before_text() {
        let mut icons = IconSettings::default();
        icons.set(IconTarget::Lock, "🔐".to_string());

        assert_eq!(
            title_with_lock("project".to_string(), true, &icons),
            "🔐 project"
        );
        assert_eq!(
            title_with_lock("project".to_string(), false, &icons),
            "project"
        );
    }

    #[test]
    fn frozen_agent_titles_use_the_configured_frozen_marker() {
        let mut icons = IconSettings::default();
        icons.set(IconTarget::FrozenAgent, "❆".to_string());

        assert_eq!(
            title_with_frozen_agent("Codex task".to_string(), true, &icons),
            "❆ Codex task"
        );
        assert_eq!(
            title_with_frozen_agent("Codex task".to_string(), false, &icons),
            "Codex task"
        );
    }
}

/// Applies the sidebar's information-density preference without changing
/// tree structure or mouse-row geometry. Tree rows remain one terminal cell
/// high; density controls the deliberate horizontal breathing room around
/// each label, preserving accessible hit targets.
pub(crate) fn apply_sidebar_density(
    mut label: Line<'static>,
    density: SidebarDensity,
) -> Line<'static> {
    let padding = match density {
        SidebarDensity::Compact => "",
        SidebarDensity::Standard => " ",
        SidebarDensity::Comfortable => "  ",
    };
    if !padding.is_empty() {
        label.spans.insert(0, Span::raw(padding));
    }
    label
}

/// Virtual rows occupy the high-id range and never cross the IPC boundary.
/// This keeps filesystem paths out of the shared tree while allowing the
/// existing tree widget to own expansion, selection, and scrolling.
pub(crate) fn virtual_folder_node_id(root: NodeId, path: &Path) -> NodeId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    path.hash(&mut hasher);
    NodeId((1_u64 << 63) | (hasher.finish() & !(1_u64 << 63)))
}

/// Synthetic child identifier for a project's file-backed chatroom. This
/// independent high range cannot collide with a real monotonically allocated
/// `NodeId` or the folder-browser hash range above it.
pub fn chatroom_node_id(project_id: NodeId) -> NodeId {
    NodeId((1_u64 << 62) | project_id.0)
}

/// Resolves a virtual chatroom row to its real owning project. The file check
/// makes delayed mouse/key input safe when another process removed the room
/// after the last render.
pub fn chatroom_project(tree: &Tree, id: NodeId, available: &HashSet<NodeId>) -> Option<NodeId> {
    tree.project_ids().into_iter().find(|project_id| {
        *project_id != ROOT_ID
            && chatroom_node_id(*project_id) == id
            && available.contains(project_id)
    })
}

fn folder_children(
    root: NodeId,
    path: &Path,
    context: &TreeItemBuildContext<'_>,
    ancestor_path: &[NodeId],
) -> Vec<TreeItem<'static, NodeId>> {
    let Some(entries) = context
        .sidebar_files
        .directories
        .get(&(root, path.to_path_buf()))
    else {
        return Vec::new();
    };
    let mut children = Vec::with_capacity(entries.len());
    let mut identifier_path = Vec::with_capacity(ancestor_path.len().saturating_add(1));
    identifier_path.extend_from_slice(ancestor_path);
    for entry in entries {
        let path = entry.path.clone();
        let is_dir = entry.is_directory;
        let label = node_label(
            Span::raw(if is_dir { "\u{1F4C1}" } else { "\u{1F4C4}" }),
            None,
            Span::raw(entry.name.clone()),
        );
        let id = virtual_folder_node_id(root, &path);
        identifier_path.push(id);
        let label = layout_tree_row(label, id, identifier_path.len().saturating_sub(1), context);
        let item = if is_dir {
            let children = if context.opened_paths.contains(&identifier_path) {
                folder_children(root, &path, context, &identifier_path)
            } else {
                Vec::new()
            };
            TreeItem::new(
                id,
                apply_sidebar_density(label, context.sidebar_density),
                children,
            )
            .expect("filesystem ids are unique")
        } else {
            TreeItem::new_leaf(id, apply_sidebar_density(label, context.sidebar_density))
        };
        children.push(item);
        identifier_path.pop();
    }
    children
}

/// A currently-resolvable virtual filesystem row. `identifier_path` is the
/// exact tree-widget path, not merely the synthetic leaf ID; nested folder
/// expansion and selection must use the complete path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEntry {
    pub root_id: NodeId,
    pub path: PathBuf,
    pub is_directory: bool,
    pub identifier_path: Vec<NodeId>,
}

/// Resolves a virtual file/folder row to its current path and full widget
/// identifier path. Re-reading makes a click safe when the filesystem
/// changed after the previous render.
pub fn folder_entry(
    tree: &Tree,
    id: NodeId,
    snapshot: &crate::filesystem::sidebar::SidebarSnapshot,
) -> Option<FolderEntry> {
    let entry = snapshot.rows.get(&id)?;
    let NodeKind::Folder { path, .. } = &tree.get(entry.root_id)?.kind else {
        return None;
    };
    (snapshot.roots.get(&entry.root_id) == Some(path)).then(|| entry.clone())
}

/// Reconstructs one persisted node's widget identifier path without leaking
/// client `App` concerns into the filesystem renderer.
pub(crate) fn tree_path(tree: &Tree, id: NodeId) -> Vec<NodeId> {
    let id = if is_compact_worktree(tree, id) {
        tree.children_of(id)
            .ok()
            .and_then(|children| children.first())
            .copied()
            .unwrap_or(id)
    } else {
        id
    };
    let mut path = vec![id];
    let mut current = id;
    while let Some(parent) = tree.parent_of(current) {
        if parent == ROOT_ID {
            break;
        }
        if !is_compact_worktree(tree, parent) {
            path.push(parent);
        }
        current = parent;
    }
    path.reverse();
    path
}

/// Picks a pane's short- or long-form title text for `panel_width`,
/// falling back to `node.name` whenever the panel is wide enough or no
/// distinct short form exists (a plain user rename, or the shell-command-
/// echo titler -- see `Node::short_name`'s doc comment).
fn display_title(node: &Node, panel_width: u16) -> &str {
    if panel_width < WIDE_TITLE_MIN_COLUMNS {
        if let Some(short_name) = &node.short_name {
            return short_name;
        }
    }
    &node.name
}

/// Whether `node_id`'s label should render mid-flash right now: it must be
/// present in `recently_created` (this client has actually observed it as a
/// fresh node -- see that field's doc comment) and its age must fall within
/// an "on" half-cycle of the pulse. Kept as its own pure function, separate
/// from `build_item`'s widget construction, so this decision is testable
/// without needing to inspect a constructed `TreeItem`'s otherwise-opaque
/// internal style (`tui_tree_widget::TreeItem` exposes neither its text nor
/// a style getter).
fn should_flash(
    node_id: NodeId,
    recently_created: &HashMap<NodeId, u128>,
    elapsed_ms: u128,
) -> bool {
    recently_created
        .get(&node_id)
        .filter(|&&created_offset_ms| elapsed_ms >= created_offset_ms)
        .map(|&created_offset_ms| elapsed_ms - created_offset_ms)
        .is_some_and(is_recently_created_flash_on)
}

/// Returns `true` if `age_ms` (time since this node's creation was first
/// observed by this client) falls within an "on" half-cycle of the
/// creation-pulse flash, and hasn't yet exceeded the flash's total window.
fn is_recently_created_flash_on(age_ms: u128) -> bool {
    age_ms < RECENTLY_CREATED_PULSE_MS
        && (age_ms / RECENTLY_CREATED_PULSE_PHASE_MS).is_multiple_of(2)
}

/// Flashes `line` by reversing video on every span, when `flash_on` is
/// true. Reversing whatever fg/bg a span already has (rather than
/// overlaying a fixed highlight color) keeps the flash readable no matter
/// what color/status a node already renders in, without needing a new
/// accent color that might clash with an existing one.
fn apply_recent_pulse(line: Line<'static>, flash_on: bool) -> Line<'static> {
    if !flash_on {
        return line;
    }
    Line::from(
        line.spans
            .into_iter()
            .map(|span| {
                let style = span.style.add_modifier(Modifier::REVERSED);
                Span::styled(span.content, style)
            })
            .collect::<Vec<_>>(),
    )
}

/// Bolds only the descriptive text span for an entry with unseen activity.
/// Done-agent bell pulsing suppresses this call entirely, so its on/off
/// boldness remains visible instead of being flattened into constant bold.
fn apply_unread_title_bold(mut line: Line<'static>, is_unread: bool) -> Line<'static> {
    if !is_unread {
        return line;
    }
    if let Some(title) = line.spans.last_mut() {
        title.style = title.style.add_modifier(Modifier::BOLD);
    }
    line
}

/// Gives the completion bell exclusive ownership of title boldness while it
/// pulses; ordinary unread panes stay bold unless their content is visible in
/// the currently focused right panel.
fn should_apply_unread_title_bold(
    status: &PaneStatus,
    has_activity_since_focus: bool,
    is_currently_focused: bool,
) -> bool {
    has_activity_since_focus
        && !is_currently_focused
        && !status
            .agent_state()
            .is_some_and(|agent| agent.completion_unread)
}

/// Presentation-only inputs shared by every pane-label variant.
#[derive(Clone, Copy)]
struct PaneLabelContext<'a> {
    elapsed_ms: u128,
    is_title_loading: bool,
    terminal_activity_phase: Option<TerminalActivityPhase>,
    agent_identifiers: &'a AgentIdentifierSettings,
    agent_model: Option<&'a str>,
    icons: &'a IconSettings,
    editor_filename: Option<&'a str>,
    /// The pane's monitored tasks, in registration order; feed both state
    /// slots.
    progress: &'a [PaneProgress],
    /// Whether a durable scheduled input is pending (its countdown is part
    /// of the title text; the long-term slot may show its marker).
    has_scheduled_input: bool,
    use_stable_glyphs: bool,
    agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode,
    attention_progress_reports: bool,
    custom_status_rules: Option<&'a ilium_core::status_rule_expression::StatusRules>,
    screen_observations: Option<&'a crate::status_screen_observations::ScreenObservations>,
    screen_pane_id: Option<NodeId>,
    icon_motion: crate::config::MotionLevel,
    activity_stale: Option<bool>,
    /// Client-only facts for the custom rules (frozen screen, spend).
    supplementary: ilium_core::status_rule_expression::SupplementaryFacts,
    attention_running_indicator: crate::agent_monitoring::AttentionRunningIndicator,
}

/// Maps the client-local output tracker onto the domain's shell phase.
pub(crate) const fn shell_output_phase(phase: TerminalActivityPhase) -> ShellOutputPhase {
    match phase {
        TerminalActivityPhase::Fast => ShellOutputPhase::Fast,
        TerminalActivityPhase::Slow => ShellOutputPhase::Slow,
    }
}

/// Builds one pane row: identity icon, long-term slot, right-now slot, then
/// the title. Which state each slot shows comes solely from
/// the selected presentation projection; this function only decides identity
/// and title styling.
fn pane_label_with_icons(
    status: &PaneStatus,
    name: &str,
    context: PaneLabelContext<'_>,
) -> Line<'static> {
    let PaneLabelContext {
        elapsed_ms,
        is_title_loading,
        agent_identifiers,
        agent_model,
        icons,
        editor_filename,
        agent_monitoring_mode,
        attention_running_indicator,
        ..
    } = context;

    // While inference is pending the row says so explicitly, followed by the
    // figure-eight animation, instead of a bare spinner.
    let title = if is_title_loading {
        let frame_index = (elapsed_ms / SPINNER_FRAME_MS) as usize % AUTO_NAMING_FRAMES.len();
        format!("{AUTO_NAMING_LABEL} {}", AUTO_NAMING_FRAMES[frame_index])
    } else {
        name.to_string()
    };
    // A restructure's title is a genuinely descriptive title, distinct from
    // an editor's filename (unlike a plain rename or the pre-restructure
    // default, where an editor's `Node::name` just *is* its filename) --
    // compose "filename — title" whenever the two differ, so the filename
    // stays visible even after the pane has been given a real title.
    let editor_text = |current_title: String| -> String {
        match editor_filename {
            Some(filename) if filename != current_title => {
                format!("{filename} \u{2014} {current_title}")
            }
            _ => current_title,
        }
    };
    let slots = pane_slot_spans(status, &context);
    let (identity, text) = match status {
        PaneStatus::PlainShell => (
            Span::styled(
                icons.glyph(IconTarget::Terminal).to_string(),
                Style::new().fg(Color::Gray),
            ),
            Span::raw(title),
        ),
        PaneStatus::Agent(agent) => {
            let class = &agent.class;
            let activity = agent.activity();
            let model_glyph = if agent_identifiers.mode == AgentIdentifierMode::Icon {
                agent_model.and_then(|model| {
                    crate::agent_toolbar::model_icon_glyph(class.clone(), model, icons)
                })
            } else {
                None
            };
            let identity = Span::raw(
                model_glyph
                    .unwrap_or_else(|| agent_node_icon(class, agent_identifiers, icons))
                    .to_string(),
            );
            let text = agent_title(class, &title, agent_identifiers.mode);
            let text = match activity {
                AgentActivity::Done => {
                    let style = if (elapsed_ms / DONE_PULSE_MS).is_multiple_of(2) {
                        Style::new().add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    };
                    Span::styled(
                        crate::pane_title::decorate_agent_title(activity, &text),
                        style,
                    )
                }
                AgentActivity::WaitingApproval => {
                    Span::styled(text, Style::new().add_modifier(Modifier::BOLD))
                }
                _ => Span::raw(text),
            };
            (identity, text)
        }
        PaneStatus::AgentUnavailable(recovery) => {
            let model_glyph = if agent_identifiers.mode == AgentIdentifierMode::Icon {
                agent_model.and_then(|model| {
                    crate::agent_toolbar::model_icon_glyph(
                        recovery.process.class.clone(),
                        model,
                        icons,
                    )
                })
            } else {
                None
            };
            (
                Span::styled(
                    model_glyph
                        .unwrap_or_else(|| {
                            agent_node_icon(&recovery.process.class, agent_identifiers, icons)
                        })
                        .to_string(),
                    Style::new().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!(
                        "{} [unavailable]",
                        agent_title(&recovery.process.class, &title, agent_identifiers.mode)
                    ),
                    Style::new().fg(Color::Gray),
                ),
            )
        }
        PaneStatus::Editor { dirty: true } => (
            Span::styled(
                icons.glyph(IconTarget::Editor).to_string(),
                Style::new().fg(Color::Magenta),
            ),
            Span::styled(
                format!("{}*", editor_text(title)),
                Style::new().fg(Color::Magenta),
            ),
        ),
        PaneStatus::Editor { dirty: false } => (
            Span::raw(icons.glyph(IconTarget::Editor).to_string()),
            Span::raw(editor_text(title)),
        ),
        PaneStatus::Board => (
            Span::styled(
                icons.glyph(IconTarget::Board).to_string(),
                Style::new().fg(Color::Cyan),
            ),
            Span::styled(name.to_string(), Style::new().fg(Color::Cyan)),
        ),
    };
    let text = if slots.quiet_running
        && attention_running_indicator
            == crate::agent_monitoring::AttentionRunningIndicator::TitleAccent
    {
        let accent = Style::new().fg(Color::Cyan).add_modifier(Modifier::ITALIC);
        Span::styled(text.content.to_string(), text.style.patch(accent))
    } else {
        text
    };
    // Custom mode: every pane kind gets exactly one status slot, so editor and
    // board titles stay aligned with agent titles, and rules may target them
    // (`PaneKind(Editor)`, `EditorDirty`, `PaneKind(Board)`). Its long-term
    // slot is always blank.
    if matches!(
        agent_monitoring_mode,
        crate::agent_monitoring::AgentMonitoringMode::Custom
            | crate::agent_monitoring::AgentMonitoringMode::Attention
    ) {
        attention_row_label(identity, slots.objective, slots.activity, text)
    } else {
        status_row_label(identity, slots.objective, slots.activity, text)
    }
}

/// A pane row's two state slots before column padding, plus whether an
/// Attention-mode agent is running quietly (which also accents its title).
struct PaneSlotSpans {
    objective: Span<'static>,
    activity: Span<'static>,
    quiet_running: bool,
}

/// The long-term and right-now slot contents of a pane row. Shared by the
/// full label and by the per-frame right-now slot that the row cache patches
/// into a cached label, so both always agree.
fn pane_slot_spans(status: &PaneStatus, context: &PaneLabelContext<'_>) -> PaneSlotSpans {
    let PaneLabelContext {
        elapsed_ms,
        terminal_activity_phase,
        icons,
        progress,
        has_scheduled_input,
        use_stable_glyphs,
        agent_monitoring_mode,
        attention_progress_reports,
        custom_status_rules,
        screen_observations,
        screen_pane_id,
        icon_motion,
        activity_stale,
        supplementary,
        attention_running_indicator,
        ..
    } = *context;
    if agent_monitoring_mode == crate::agent_monitoring::AgentMonitoringMode::Custom {
        let custom = custom_status_rules.map_or_else(
            || Span::raw(""),
            |rules| {
                crate::status_rule_visual::status_span(
                    crate::status_rule_visual::StatusSpanContext {
                        rules,
                        status,
                        progress,
                        scheduled_input: has_scheduled_input,
                        shell_output: terminal_activity_phase.map(shell_output_phase),
                        activity_stale,
                        supplementary,
                        screen_matches: &|pattern| match (screen_observations, screen_pane_id) {
                            (Some(observations), Some(pane_id)) => {
                                observations.observe(pane_id, pattern)
                            }
                            _ => ilium_core::status_rule_expression::Observation::Unknown,
                        },
                        icons,
                        use_stable_glyphs,
                        elapsed_millis: u64::try_from(elapsed_ms).unwrap_or(u64::MAX),
                        motion: icon_motion,
                    },
                )
            },
        );
        return PaneSlotSpans {
            objective: Span::raw(""),
            activity: custom,
            quiet_running: false,
        };
    }
    let signals = crate::agent_monitoring::displayed_pane_signals(
        agent_monitoring_mode,
        attention_progress_reports,
        attention_running_indicator,
        status,
        progress,
        has_scheduled_input,
        terminal_activity_phase.map(shell_output_phase),
    );
    let quiet_running = agent_monitoring_mode
        == crate::agent_monitoring::AgentMonitoringMode::Attention
        && crate::agent_monitoring::is_running_quietly(
            status,
            crate::agent_monitoring::attention_status_target(
                status,
                crate::agent_monitoring::attention_progress_for_policy(
                    ilium_core::representative_progress(progress),
                    attention_progress_reports,
                ),
            ),
        );
    let activity = if quiet_running && signals.now == NowSignal::Working {
        attention_running_span(
            attention_running_indicator,
            icons,
            elapsed_ms,
            use_stable_glyphs,
        )
    } else {
        crate::status_icons::now_span(signals.now, icons, elapsed_ms, use_stable_glyphs)
    };
    PaneSlotSpans {
        objective: crate::status_icons::objective_span(signals.objective, icons, use_stable_glyphs),
        activity,
        quiet_running,
    }
}

/// The fully padded right-now slot (span 2) of a pane row, exactly as
/// `build_item` composes it: the slot content, the stale-detection warning
/// that replaces it, and the custom-mode second-icon widening.
fn pane_activity_slot(
    status: &PaneStatus,
    context: &PaneLabelContext<'_>,
    freshness_warning: bool,
    custom_second_icon: bool,
) -> Span<'static> {
    let slots = pane_slot_spans(status, context);
    let activity = if freshness_warning {
        Span::styled("⚠", Style::new().fg(Color::Yellow))
    } else {
        slots.activity
    };
    let padded = if matches!(
        context.agent_monitoring_mode,
        crate::agent_monitoring::AgentMonitoringMode::Custom
            | crate::agent_monitoring::AgentMonitoringMode::Attention
    ) {
        let width = attention_now_column_width(
            !slots.objective.content.is_empty(),
            !activity.content.is_empty(),
        );
        fixed_width_icon_span(activity, width)
    } else {
        fixed_width_icon_span(activity, crate::status_icons::NOW_COLUMN_WIDTH)
    };
    if custom_second_icon {
        fixed_width_icon_span(padded, CUSTOM_SECOND_ICON_SLOT_WIDTH)
    } else {
        padded
    }
}

/// One-cell-wide activity glyphs are padded by `status_row_label`, so every
/// variant here stays within `NOW_COLUMN_WIDTH`.
pub(crate) fn attention_running_span(
    indicator: crate::agent_monitoring::AttentionRunningIndicator,
    icons: &IconSettings,
    elapsed_ms: u128,
    use_stable_glyphs: bool,
) -> Span<'static> {
    use crate::agent_monitoring::AttentionRunningIndicator as Indicator;
    let running_dot = if use_stable_glyphs { "*" } else { "\u{25CF}" };
    match indicator {
        Indicator::Off | Indicator::TitleAccent => Span::raw(""),
        Indicator::Icon => {
            crate::status_icons::now_span(NowSignal::Working, icons, elapsed_ms, use_stable_glyphs)
        }
        Indicator::Spinner => {
            let frame_index = (elapsed_ms / SPINNER_FRAME_MS) as usize % SPINNER_FRAMES.len();
            Span::styled(
                SPINNER_FRAMES[frame_index].to_string(),
                Style::new().fg(Color::Cyan),
            )
        }
        Indicator::PulsingDot => {
            let style = if (elapsed_ms / ATTENTION_PULSE_MS).is_multiple_of(2) {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::DIM)
            };
            Span::styled(running_dot, style)
        }
        Indicator::SteadyDot => Span::styled(
            running_dot,
            Style::new().fg(Color::Cyan).add_modifier(Modifier::DIM),
        ),
    }
}

/// Default-icon wrapper retained for focused unit tests and callers that do
/// not own the global settings object. Production tree rendering always uses
/// `pane_label_with_icons` with the live persisted icon map.
#[cfg(test)]
fn pane_label(
    status: &PaneStatus,
    name: &str,
    elapsed_ms: u128,
    is_title_loading: bool,
    agent_identifiers: &AgentIdentifierSettings,
    editor_filename: Option<&str>,
) -> Line<'static> {
    let mut icons = IconSettings::default();
    icons.set(
        IconTarget::Claude,
        agent_identifiers.claude_icon.glyph().to_string(),
    );
    icons.set(
        IconTarget::Codex,
        agent_identifiers.codex_icon.glyph().to_string(),
    );
    icons.set(
        IconTarget::Antigravity,
        agent_identifiers.antigravity_icon.glyph().to_string(),
    );
    pane_label_with_icons(
        status,
        name,
        PaneLabelContext {
            elapsed_ms,
            is_title_loading,
            terminal_activity_phase: None,
            agent_identifiers,
            icons: &icons,
            editor_filename,
            progress: &[],
            has_scheduled_input: false,
            use_stable_glyphs: false,
            agent_model: None,
            agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
            attention_progress_reports: true,
            custom_status_rules: None,
            supplementary: Default::default(),
            screen_observations: None,
            screen_pane_id: None,
            icon_motion: crate::config::MotionLevel::Full,
            activity_stale: None,
            attention_running_indicator:
                crate::agent_monitoring::AttentionRunningIndicator::default(),
        },
    )
}

/// Rounds partial seconds up so a newly accepted 30-second timer says `30s`
/// immediately, then chooses the shortest unambiguous clock-style phrase.
fn human_readable_countdown(remaining_millis: u64) -> String {
    let total_seconds = remaining_millis.saturating_add(999) / 1000;
    let hours = total_seconds / 3600;
    let minutes = total_seconds % 3600 / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        return format!("{hours}h {minutes:02}m {seconds:02}s");
    }
    if minutes > 0 {
        return format!("{minutes}m {seconds:02}s");
    }
    if seconds > 0 {
        return format!("{seconds}s");
    }
    "now".to_string()
}

/// Builds a non-pane row (container, folder, chatroom) with the same fixed
/// columns as a pane row, both state slots blank, so every title in the
/// sidebar starts at the same column.
fn node_label(
    node_icon: Span<'static>,
    now_icon: Option<Span<'static>>,
    text: Span<'static>,
) -> Line<'static> {
    status_row_label(node_icon, Span::raw(""), now_icon.unwrap_or_default(), text)
}

/// The one row layout: identity, long-term slot, right-now slot, title. The
/// columns are measured in terminal display cells, not Rust string length,
/// so a double-width emoji cannot shift one row's text relative to another's.
fn status_row_label(
    identity: Span<'static>,
    objective: Span<'static>,
    now: Span<'static>,
    text: Span<'static>,
) -> Line<'static> {
    Line::from(vec![
        fixed_width_icon_span(identity, NODE_ICON_COLUMN_WIDTH),
        fixed_width_icon_span(objective, crate::status_icons::OBJECTIVE_COLUMN_WIDTH),
        fixed_width_icon_span(now, crate::status_icons::NOW_COLUMN_WIDTH),
        text,
    ])
}

/// Reserve one status column in Attention mode, including when empty.
/// Retain both styled glyphs if a future signal combination supplies two.
fn attention_row_label(
    identity: Span<'static>,
    objective: Span<'static>,
    now: Span<'static>,
    text: Span<'static>,
) -> Line<'static> {
    let has_objective = !objective.content.is_empty();
    let has_now = !now.content.is_empty();
    Line::from(vec![
        fixed_width_icon_span(identity, NODE_ICON_COLUMN_WIDTH),
        fixed_width_icon_span(
            objective,
            if has_objective {
                crate::status_icons::OBJECTIVE_COLUMN_WIDTH
            } else {
                0
            },
        ),
        fixed_width_icon_span(now, attention_now_column_width(has_objective, has_now)),
        text,
    ])
}

/// Width of the Attention-mode right-now column, which absorbs the
/// long-term column when that one is empty.
fn attention_now_column_width(has_objective: bool, has_now: bool) -> usize {
    if has_now || !has_objective {
        if has_objective {
            crate::status_icons::NOW_COLUMN_WIDTH
        } else {
            crate::status_icons::OBJECTIVE_COLUMN_WIDTH
        }
    } else {
        0
    }
}

/// A workspace pane's second line starts under its title, not under the
/// identity/status columns. Its content is measured in terminal cells so a
/// long branch retains both recognizable ends in a narrow sidebar.
fn worktree_branch_line(
    branch: &str,
    icon: &str,
    panel_width: u16,
    depth: usize,
    density: SidebarDensity,
    has_attention: bool,
    title_offset: usize,
) -> Line<'static> {
    let density_width = match density {
        SidebarDensity::Compact => 0,
        SidebarDensity::Standard => 1,
        SidebarDensity::Comfortable => 2,
    };
    let prefix_width = density_width + title_offset;
    let content_width = usize::from(panel_width)
        .saturating_sub(2) // enclosing panel border
        .saturating_sub(depth + usize::from(TREE_EXPAND_SYMBOL_WIDTH))
        .saturating_sub(prefix_width);
    let attention_width = usize::from(has_attention) * 2;
    let branch_width = content_width
        .saturating_sub(UnicodeWidthStr::width(icon))
        .saturating_sub(1)
        .saturating_sub(attention_width);
    let mut spans = vec![
        Span::raw(" ".repeat(prefix_width)),
        Span::styled(format!("{icon} "), Style::new().fg(Color::DarkGray)),
        Span::styled(
            elide_middle(branch, branch_width),
            Style::new().fg(Color::DarkGray),
        ),
    ];
    if has_attention {
        spans.push(Span::styled(" !", Style::new().fg(Color::Red)));
    }
    Line::from(spans)
}

pub(crate) fn elide_middle(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let graphemes: Vec<&str> = UnicodeSegmentation::graphemes(text, true).collect();
    let mut left = 0;
    let mut right = graphemes.len();
    let mut remaining = max_width - 1;
    let mut prefer_left = true;
    while left < right {
        let next = if prefer_left {
            graphemes[left]
        } else {
            graphemes[right - 1]
        };
        let width = UnicodeWidthStr::width(next);
        if width > remaining {
            break;
        }
        remaining -= width;
        if prefer_left {
            left += 1;
        } else {
            right -= 1;
        }
        prefer_left = !prefer_left;
    }
    format!(
        "{}…{}",
        graphemes[..left].concat(),
        graphemes[right..].concat()
    )
}

/// Terminal-cell offset of the long-term slot within a row label, measured
/// from the label's first cell (after sidebar-density padding).
pub(crate) const OBJECTIVE_SLOT_OFFSET: u16 = NODE_ICON_COLUMN_WIDTH as u16;
/// Custom mode + Second icon: the custom status slot grows by one cell so a
/// blocking-error glyph fits right of the (up to two-cell) rule icon while
/// the separating cell before the title stays blank. Every pane row gets the
/// wider slot, error or not, so titles stay aligned.
pub(crate) const CUSTOM_SECOND_ICON_SLOT_WIDTH: usize =
    crate::status_icons::OBJECTIVE_COLUMN_WIDTH + 1;
/// Where the error glyph sits inside that widened slot: right after the
/// two cells the rule icon may occupy.
pub(crate) const CUSTOM_ERROR_CELL_OFFSET: usize = 2;
/// Terminal-cell offset of the right-now slot within a row label.
pub(crate) const NOW_SLOT_OFFSET: u16 =
    (NODE_ICON_COLUMN_WIDTH + crate::status_icons::OBJECTIVE_COLUMN_WIDTH) as u16;

/// Pads an icon span without losing its color or emphasis, so status cues
/// stay intact while every label shares the same text start column.
fn fixed_width_icon_span(icon: Span<'static>, column_width: usize) -> Span<'static> {
    Span::styled(
        fixed_width_icon_column(&icon.content, column_width),
        icon.style,
    )
}

/// Pads `icon` to exactly `column_width` terminal display cells. If a
/// terminal renders a glyph wider than its reserved column, leave it intact
/// rather than truncating a Unicode sequence; all project icons fit today.
fn fixed_width_icon_column(icon: &str, column_width: usize) -> String {
    let padding_width = column_width.saturating_sub(UnicodeWidthStr::width(icon));
    format!("{icon}{}", " ".repeat(padding_width))
}

/// Human-readable name for an `AgentClass`, shown as a prefix before the
/// pane's own name.
fn agent_class_label(class: &AgentClass) -> String {
    format!("{}:", class.label())
}

/// Chooses the first fixed-width column's glyph. Name/letter/hidden modes
/// deliberately leave it blank; their representation lives in the text
/// prefix, while the activity column remains independent and visible.
fn agent_node_icon<'a>(
    class: &AgentClass,
    settings: &AgentIdentifierSettings,
    icons: &'a IconSettings,
) -> &'a str {
    if settings.mode != AgentIdentifierMode::Icon {
        return "";
    }
    match class {
        AgentClass::Claude => icons.glyph(IconTarget::Claude),
        AgentClass::Codex => icons.glyph(IconTarget::Codex),
        AgentClass::Antigravity => icons.glyph(IconTarget::Antigravity),
        AgentClass::Other(_) => icons.glyph(IconTarget::OtherAgent),
    }
}

/// Produces the optional type prefix that precedes a pane's inferred/user
/// title. The provider registry reserves `C:`, `X:`, and `A:` for Claude,
/// Codex, and Antigravity respectively, keeping each built-in distinct at one
/// letter while arbitrary custom signatures retain their initial.
fn agent_text_prefix(class: &AgentClass, mode: AgentIdentifierMode) -> String {
    match mode {
        AgentIdentifierMode::FullName => agent_class_label(class),
        AgentIdentifierMode::Letter => match class {
            AgentClass::Claude => "C:".to_string(),
            AgentClass::Codex => "X:".to_string(),
            AgentClass::Antigravity => "A:".to_string(),
            AgentClass::Other(name) => name
                .chars()
                .next()
                .map(|letter| format!("{}:", letter.to_uppercase()))
                .unwrap_or_default(),
        },
        AgentIdentifierMode::Icon | AgentIdentifierMode::Hidden => String::new(),
    }
}

/// Joins the selected type representation to a pane title without leaving a
/// stray leading space in icon/hidden mode.
fn agent_title(class: &AgentClass, title: &str, mode: AgentIdentifierMode) -> String {
    let prefix = agent_text_prefix(class, mode);
    if prefix.is_empty() {
        title.to_string()
    } else {
        format!("{prefix} {title}")
    }
}

thread_local! {
    /// Whether the attention queue's one-row button is reserved above the
    /// toolbar. Thread-local, not a process global: the UI is single-threaded
    /// and parallel tests must not see each other's setting.
    static ATTENTION_BUTTON_LARGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ATTENTION_BUTTON_RESERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TREE_TOOLBAR_ALWAYS_VISIBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Reserves (or releases) the attention queue's button row. The app calls
/// this at the start of every frame and whenever the attention mode changes,
/// so the drawn layout, pointer hit testing and every other consumer of this
/// module's geometry read the same value. Absent a call the tree panel is laid
/// out exactly as before.
pub fn set_attention_button_reserved(reserved: bool) {
    ATTENTION_BUTTON_RESERVED.with(|cell| cell.set(reserved));
}

pub fn set_attention_button_large(large: bool) {
    ATTENTION_BUTTON_LARGE.with(|cell| cell.set(large));
}

pub fn set_tree_toolbar_always_visible(visible: bool) {
    TREE_TOOLBAR_ALWAYS_VISIBLE.with(|cell| cell.set(visible));
}

/// Splits the tree panel's interior into the list, the attention button row
/// (zero rows unless reserved and the panel is tall enough), the frame rule
/// above the toolbar (zero rows when frames are off or the panel is too
/// short), and the toolbar. The single source for `list_area`,
/// `attention_button_area`, `toolbar_rule_area` and `toolbar_area`, so drawing
/// and hit testing cannot disagree.
fn vertical_sections_with_button(area: Rect) -> [Rect; 4] {
    // Padding moves the list, rule and toolbar in from the border together.
    let inner = crate::padding::tree_padding().inset(theme::block(false).inner(area));
    let rule_rows = u16::from(
        theme::section_frames_enabled() && inner.height >= TOOLBAR_HEIGHT.saturating_add(3),
    );
    let requested_button_rows = if ATTENTION_BUTTON_LARGE.with(std::cell::Cell::get) {
        3
    } else {
        1
    };
    let button_rows = if ATTENTION_BUTTON_RESERVED.with(std::cell::Cell::get)
        && inner.height >= TOOLBAR_HEIGHT.saturating_add(rule_rows).saturating_add(3)
    {
        if inner.height > TOOLBAR_HEIGHT + rule_rows + requested_button_rows {
            requested_button_rows
        } else {
            1
        }
    } else {
        0
    };
    let [list, button, rule, toolbar] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(button_rows),
            Constraint::Length(rule_rows),
            Constraint::Length(TOOLBAR_HEIGHT),
        ])
        .areas(inner);
    [list, button, rule, toolbar]
}

fn vertical_sections(area: Rect) -> [Rect; 3] {
    let [list, _button, rule, toolbar] = vertical_sections_with_button(area);
    [list, rule, toolbar]
}

/// The one-row strip between the list and the toolbar that holds the
/// attention queue button, when it is reserved and fits.
pub fn attention_button_area(area: Rect) -> Option<Rect> {
    let button = vertical_sections_with_button(area)[1];
    (button.height > 0).then_some(button)
}

/// Returns the interior list region, excluding the persistent two-row hover
/// toolbar. Labels use this complete width; row actions temporarily overlay
/// only the hovered row's trailing cells.
pub fn list_area(area: Rect) -> Rect {
    vertical_sections(area)[0]
}

/// The full-outer-width row of the frame rule above the toolbar, if drawn.
pub fn toolbar_rule_area(area: Rect) -> Option<Rect> {
    let rule = vertical_sections(area)[1];
    (rule.height > 0).then(|| Rect::new(area.x, rule.y, area.width, 1))
}

/// Returns the bottom two rows that reveal creation icons on hover.
pub fn toolbar_area(area: Rect) -> Rect {
    vertical_sections(area)[2]
}

/// Returns the toolbar action at a terminal coordinate, if any.
pub fn toolbar_action_at(area: Rect, position: Position) -> Option<TreeToolbarAction> {
    toolbar_button_rects(area)
        .into_iter()
        .find_map(|(action, button_area)| button_area.contains(position).then_some(action))
}

/// Button rectangles shared by drawing and hit testing. Creation actions
/// flow from the left; `Restructure` and `Settings` are anchored at the far
/// right (Restructure immediately before Settings) and never move as the
/// panel expands. On a narrow panel, only left actions that fit before
/// Restructure are included.
pub fn toolbar_button_rects(area: Rect) -> Vec<(TreeToolbarAction, Rect)> {
    const BUTTON_VISIBLE_WIDTH: u16 = TOOLBAR_BUTTON_WIDTH - 1;
    let toolbar = toolbar_area(area);
    if toolbar.width < BUTTON_VISIBLE_WIDTH {
        return Vec::new();
    }
    let settings_area = Rect::new(
        toolbar.right() - BUTTON_VISIBLE_WIDTH,
        toolbar.y,
        BUTTON_VISIBLE_WIDTH,
        toolbar.height,
    );
    let restructure_area = Rect::new(
        settings_area.x.saturating_sub(TOOLBAR_BUTTON_WIDTH),
        toolbar.y,
        BUTTON_VISIBLE_WIDTH,
        toolbar.height,
    );
    let mut buttons = Vec::with_capacity(TreeToolbarAction::LEFT_ALIGNED.len() + 2);
    for (index, action) in TreeToolbarAction::LEFT_ALIGNED.iter().enumerate() {
        let x = toolbar.x + index as u16 * TOOLBAR_BUTTON_WIDTH;
        let button_area = Rect::new(x, toolbar.y, BUTTON_VISIBLE_WIDTH, toolbar.height);
        if button_area.right() > restructure_area.x {
            break;
        }
        buttons.push((*action, button_area));
    }
    buttons.push((TreeToolbarAction::Restructure, restructure_area));
    buttons.push((TreeToolbarAction::Settings, settings_area));
    buttons
}

/// Maps the layout entry at `index` to its toolbar action.
pub(crate) fn toolbar_action_for(
    index: usize,
    entry: &crate::tree_toolbar_layout::TreeToolbarEntry,
) -> TreeToolbarAction {
    use crate::tree_toolbar_layout::TreeToolbarEntry as Entry;
    match entry {
        Entry::Search => TreeToolbarAction::Search,
        Entry::WeeklyUsage => TreeToolbarAction::WeeklyUsage,
        Entry::Project => TreeToolbarAction::Project,
        Entry::Shell => TreeToolbarAction::Shell,
        Entry::Claude => TreeToolbarAction::Agent(BuiltinAgentProvider::Claude),
        Entry::Codex => TreeToolbarAction::Agent(BuiltinAgentProvider::Codex),
        Entry::Antigravity => TreeToolbarAction::Agent(BuiltinAgentProvider::Antigravity),
        Entry::Editor => TreeToolbarAction::Editor,
        Entry::Board => TreeToolbarAction::Board,
        Entry::Group => TreeToolbarAction::Group,
        Entry::Split => TreeToolbarAction::Split,
        Entry::Folder => TreeToolbarAction::Folder,
        Entry::ActivityFilter => TreeToolbarAction::ActivityFilter,
        Entry::Restructure => TreeToolbarAction::Restructure,
        Entry::Settings => TreeToolbarAction::Settings,
        Entry::CustomAgent(_) => TreeToolbarAction::CustomAgent(index),
    }
}

/// One layout supplies drawing, previews and pointer targets. The default
/// suffix stays at the right edge so the eye and settings remain reachable in
/// a narrow tree; a custom order is laid out in the exact requested order.
pub(crate) fn configured_toolbar_button_rects(
    area: Rect,
    layout: &crate::tree_toolbar_layout::TreeToolbarLayout,
) -> Vec<(TreeToolbarAction, Rect)> {
    configured_toolbar_rects_in_strip(toolbar_area(area), layout)
}

pub(crate) fn configured_toolbar_rects_in_strip(
    toolbar: Rect,
    layout: &crate::tree_toolbar_layout::TreeToolbarLayout,
) -> Vec<(TreeToolbarAction, Rect)> {
    let visible_width = TOOLBAR_BUTTON_WIDTH - 1;
    if toolbar.width < visible_width {
        return Vec::new();
    }
    let suffix = crate::tree_toolbar_layout::TreeToolbarLayout::ANCHORED_SUFFIX;
    let anchored = layout.entries.ends_with(&suffix);
    let left_count = if anchored {
        layout.entries.len() - suffix.len()
    } else {
        layout.entries.len()
    };
    let reserved = if anchored {
        (suffix.len() as u16 * TOOLBAR_BUTTON_WIDTH - 1).min(toolbar.width)
    } else {
        0
    };
    let left_end = toolbar.right().saturating_sub(reserved);
    let mut buttons = Vec::new();
    for (index, entry) in layout.entries.iter().take(left_count).enumerate() {
        let x = toolbar
            .x
            .saturating_add((index as u16).saturating_mul(TOOLBAR_BUTTON_WIDTH));
        if x.saturating_add(visible_width) > left_end {
            break;
        }
        buttons.push((
            toolbar_action_for(index, entry),
            Rect::new(x, toolbar.y, visible_width, toolbar.height),
        ));
    }
    if anchored {
        for (index, entry) in suffix.iter().rev().enumerate() {
            let entry_index = layout.entries.len() - 1 - index;
            let offset =
                visible_width.saturating_add((index as u16).saturating_mul(TOOLBAR_BUTTON_WIDTH));
            if offset > toolbar.width {
                break;
            }
            let x = toolbar.right().saturating_sub(offset);
            buttons.push((
                toolbar_action_for(entry_index, entry),
                Rect::new(x, toolbar.y, visible_width, toolbar.height),
            ));
        }
        buttons.sort_by_key(|(_, rect)| rect.x);
    }
    buttons
}

pub(crate) fn configured_toolbar_action_at(
    area: Rect,
    position: Position,
    layout: &crate::tree_toolbar_layout::TreeToolbarLayout,
) -> Option<TreeToolbarAction> {
    configured_toolbar_button_rects(area, layout)
        .into_iter()
        .find_map(|(action, button)| button.contains(position).then_some(action))
}

/// Whether `id` has an automatic title source `TreeRowAction::Retitle` can
/// actually (re-)trigger -- an agent pane, or a plain-shell terminal (see
/// `crate::terminal_naming`). A group has no title-inference worker at all,
/// and an editor pane's title is just its file name, not LLM-inferred --
/// both are filtered out of the row-action strip entirely (rendering and
/// hit-testing alike) rather than left clickable only to hit
/// `App::action_request_retitle`'s "doesn't support automatic titling"
/// fallback.
fn row_supports_retitle(tree: &Tree, id: NodeId) -> bool {
    matches!(
        tree.get(id).map(|node| &node.kind),
        Some(NodeKind::Pane {
            status: PaneStatus::Agent(..) | PaneStatus::PlainShell,
            ..
        })
    )
}

/// Returns the row actions applicable to `id`'s node kind/status, in the
/// same left-to-right order as `TreeRowAction::ALL` -- see
/// `row_supports_retitle` for why `Retitle` is sometimes excluded.
fn applicable_row_actions(
    tree: &Tree,
    id: NodeId,
    show_management_actions: bool,
) -> &'static [TreeRowAction] {
    const HIDDEN_PANE: [TreeRowAction; 2] = [TreeRowAction::Close, TreeRowAction::Retitle];
    const HIDDEN_BASIC: [TreeRowAction; 1] = [TreeRowAction::Close];
    const HIDDEN_PROJECT: [TreeRowAction; 3] = [
        TreeRowAction::Close,
        TreeRowAction::ProjectRestructure,
        TreeRowAction::AskForUpdate,
    ];
    const MANAGEMENT_BASIC: [TreeRowAction; 4] = [
        TreeRowAction::Rename,
        TreeRowAction::MoveUp,
        TreeRowAction::MoveDown,
        TreeRowAction::Close,
    ];
    const MANAGEMENT_RETITLE: [TreeRowAction; 5] = [
        TreeRowAction::Rename,
        TreeRowAction::MoveUp,
        TreeRowAction::MoveDown,
        TreeRowAction::Close,
        TreeRowAction::Retitle,
    ];
    const MANAGEMENT_PROJECT: [TreeRowAction; 6] = [
        TreeRowAction::Rename,
        TreeRowAction::MoveUp,
        TreeRowAction::MoveDown,
        TreeRowAction::Close,
        TreeRowAction::ProjectRestructure,
        TreeRowAction::AskForUpdate,
    ];
    if tree.get(id).is_some_and(Node::is_worktree) {
        return &[];
    }
    if tree.worktree_container_for_node(id).is_some() {
        return if row_supports_retitle(tree, id) {
            &HIDDEN_PANE
        } else {
            &HIDDEN_BASIC
        };
    }
    if !show_management_actions {
        if tree.get(id).is_some_and(Node::is_project) {
            return &HIDDEN_PROJECT;
        }
        return if row_supports_retitle(tree, id) {
            &HIDDEN_PANE
        } else {
            &HIDDEN_BASIC
        };
    }
    if tree.get(id).is_some_and(Node::is_project) {
        &MANAGEMENT_PROJECT
    } else if row_supports_retitle(tree, id) {
        &MANAGEMENT_RETITLE
    } else {
        &MANAGEMENT_BASIC
    }
}

/// Returns the row action at `position` for a hovered row, using the
/// far-right cells of the list for the edit/up/down/close/retitle targets --
/// filtered to whichever of those actually apply to `id` (see
/// `applicable_row_actions`), so a click that lands where `Retitle` would be
/// on an eligible row is a no-op on a group or editor row instead.
pub fn row_action_at(
    tree: &Tree,
    id: NodeId,
    area: Rect,
    row: u16,
    position: Position,
    show_management_actions: bool,
) -> Option<TreeRowAction> {
    let list = list_area(area);
    if row < list.y || row >= list.bottom() || position.y != row {
        return None;
    }
    let actions = applicable_row_actions(tree, id, show_management_actions);
    TreeRowActionStrip::for_actions(area, actions.len())?.action_at(position, actions)
}

/// Uses the widget's fresh layout query, including separator rows and the
/// viewport's fitting/clipping policy. Cached last-render rows can be stale
/// after expansion, scrolling or a tree update before the next frame.
fn item_at_position(
    items: &[TreeItem<'static, NodeId>],
    state: &TreeState<NodeId>,
    list: Rect,
    position: Position,
    show_project_separators: bool,
) -> Option<(NodeId, u16, usize)> {
    let (flattened, line) =
        state.item_at_position(items, list, position, show_project_separators)?;
    Some((
        flattened.identifier.last().copied()?,
        line,
        flattened.depth(),
    ))
}

/// Returns a node only when `position` is on one of the actually visible
/// item lines, never on blank space below the final item. `items` is a
/// previously built `build_tree_items` result -- hit-testing only needs
/// node identifiers and row structure, neither of which depends on label
/// text (elapsed-time animation, loading spinners), so the caller is free
/// to reuse the same `items` across every mouse-move as long as the tree
/// itself hasn't changed -- see `App::tree_node_at`/`TreeItemCache`.
pub fn node_at_position(
    items: &[TreeItem<'static, NodeId>],
    state: &TreeState<NodeId>,
    area: Rect,
    position: Position,
    show_project_separators: bool,
) -> Option<TreeNodeHit> {
    let list = list_area(area);
    let (id, line, _) = item_at_position(items, state, list, position, show_project_separators)?;
    Some(TreeNodeHit {
        id,
        row: position.y,
        line,
    })
}

/// Which state slot (if any) of which row `position` is over, and the cell
/// where that slot's glyph starts (the tooltip anchor). Mirrors the vendored
/// tree widget's row layout: one guide cell per depth level, a two-cell
/// expand symbol, the sidebar-density padding, then the label's fixed
/// identity/long-term/right-now columns.
pub fn status_slot_at_position(
    items: &[TreeItem<'static, NodeId>],
    state: &TreeState<NodeId>,
    area: Rect,
    position: Position,
    density: SidebarDensity,
    show_project_separators: bool,
) -> Option<(NodeId, crate::status_icons::StatusSlot, Position)> {
    use crate::status_icons::{StatusSlot, NOW_COLUMN_WIDTH, OBJECTIVE_COLUMN_WIDTH};

    let list = list_area(area);
    let (id, line, depth) =
        item_at_position(items, state, list, position, show_project_separators)?;
    if line != 0 {
        return None;
    }
    let depth = u16::try_from(depth).ok()?;
    let density_padding = match density {
        SidebarDensity::Compact => 0,
        SidebarDensity::Standard => 1,
        SidebarDensity::Comfortable => 2,
    };
    let label_x = list.x + depth + TREE_EXPAND_SYMBOL_WIDTH + density_padding;
    let objective_x = label_x + OBJECTIVE_SLOT_OFFSET;
    let now_x = label_x + NOW_SLOT_OFFSET;
    let slot = if (label_x..objective_x).contains(&position.x) {
        (StatusSlot::Identity, label_x)
    } else if (objective_x..objective_x + OBJECTIVE_COLUMN_WIDTH as u16).contains(&position.x) {
        (StatusSlot::Objective, objective_x)
    } else if (now_x..now_x + NOW_COLUMN_WIDTH as u16).contains(&position.x) {
        (StatusSlot::Now, now_x)
    } else {
        return None;
    };
    Some((id, slot.0, Position::new(slot.1, position.y)))
}

/// Width of the vendored tree widget's expand/collapse symbol (`▶ `, `▼ `,
/// or two spaces for a leaf).
const TREE_EXPAND_SYMBOL_WIDTH: u16 = 2;

/// Caches the structural `TreeItem` list built with fixed/empty
/// animation inputs (`elapsed_ms: 0`, no loading/recently-created state) --
/// exactly what hit-testing needs and nothing that varies frame-to-frame.
/// Rebuilding only happens when `version` (the caller's tree-change counter)
/// or `TreeOrder` changes, so a mouse-move flood over an unchanged view costs
/// one `Vec` lookup instead of a full recursive rebuild with fresh labels.
/// See `App::tree_hit_test_cache`.
#[derive(Default)]
pub struct TreeItemCache {
    version: Option<u64>,
    tree_order: Option<TreeOrder>,
    cost_epoch: u64,
    /// Collapsed containers and folders build no subtree, so the items
    /// depend on which paths are open. A handful of paths; comparing them
    /// per lookup is far cheaper than a rebuild.
    opened_paths: HashSet<Vec<NodeId>>,
    items: Vec<TreeItem<'static, NodeId>>,
}

impl TreeItemCache {
    /// Returns the cached items for `tree`, rebuilding first if `version`
    /// doesn't match the last build this cache served.
    pub fn get_or_build(
        &mut self,
        tree: &Tree,
        version: u64,
        tree_order: TreeOrder,
        opened_paths: &HashSet<Vec<NodeId>>,
    ) -> &[TreeItem<'static, NodeId>] {
        self.get_or_build_ranked(
            tree,
            version,
            tree_order,
            opened_paths,
            (&HashMap::new(), 0),
            (&Default::default(), &HashSet::new(), None, None),
        )
    }

    /// [`Self::get_or_build`] for `CostDescending`: `cost_epoch` changes
    /// whenever `cost_ranks` does, which invalidates the cached order.
    pub fn get_or_build_ranked(
        &mut self,
        tree: &Tree,
        version: u64,
        tree_order: TreeOrder,
        opened_paths: &HashSet<Vec<NodeId>>,
        cost: (&HashMap<NodeId, f64>, u64),
        filesystem: (
            &crate::filesystem::sidebar::SidebarSnapshot,
            &HashSet<NodeId>,
            Option<&crate::resource_queue::ResourceUi>,
            Option<&HashSet<NodeId>>,
        ),
    ) -> &[TreeItem<'static, NodeId>] {
        let (cost_ranks, cost_epoch) = cost;
        let (sidebar_files, chatroom_projects, resources, visibility) = filesystem;
        if self.version != Some(version)
            || self.tree_order != Some(tree_order)
            || self.cost_epoch != cost_epoch
            || &self.opened_paths != opened_paths
        {
            // `panel_width` only selects which title text a label carries;
            // hit-testing only needs row structure and node identifiers, so
            // any width is correct here.
            self.items = build_tree_items(
                tree,
                TreeItemBuildContext {
                    pane_placeholders: None,
                    visibility,
                    custom_agent_labels: None,
                    layout: None,
                    elapsed_ms: 0,
                    terminal_activity_elapsed_ms: 0,
                    current_unix_millis: 0,
                    detection_evidence: None,
                    titles_loading: &HashSet::new(),
                    recently_created: &HashMap::new(),
                    terminal_activity: &TerminalActivityTracker::default(),
                    focused_pane_id: None,
                    agent_identifiers: &AgentIdentifierSettings::default(),
                    agent_models: &HashMap::new(),
                    icons: &IconSettings::default(),
                    workspace_git_statuses: &HashMap::new(),
                    show_worktree_branch_line: true,
                    tree_order,
                    cost_ranks,
                    cost: None,
                    sidebar_density: SidebarDensity::default(),
                    use_stable_glyphs: false,
                    agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                    attention_progress_reports: true,
                    custom_status_rules: None,
                    screen_observations: None,
                    screen_pane_id: None,
                    icon_motion: crate::config::MotionLevel::Full,
                    attention_running_indicator:
                        crate::agent_monitoring::AttentionRunningIndicator::default(),
                    show_inferred_title_icons: false,
                    frozen_panes: &HashSet::new(),
                    blocking_errors: None,
                    pane_view: None,
                    panel_width: 0,
                    opened_paths,
                    sidebar_files,
                    chatroom_projects,
                    resources,
                    panes: &HashMap::new(),
                },
            );
            self.version = Some(version);
            self.tree_order = Some(tree_order);
            self.cost_epoch = cost_epoch;
            self.opened_paths.clone_from(opened_paths);
        }
        &self.items
    }
}

/// Test-only predicate for the recently-created flash's complete lifetime.
/// Production scheduling now gathers this state together with exact phase
/// boundaries in `App::animation_requirements`.
#[cfg(test)]
fn any_recently_created_within_window(
    recently_created: &HashMap<NodeId, u128>,
    elapsed_ms: u128,
) -> bool {
    recently_created.values().any(|&created_offset_ms| {
        elapsed_ms >= created_offset_ms
            && elapsed_ms - created_offset_ms < RECENTLY_CREATED_PULSE_MS
    })
}

/// Draws the tree panel into `area`, bordered brighter when `focused`.
/// `elapsed_ms` drives the Working spinner, WaitingBackground clock, and Done pulse animations.
pub(crate) fn render(
    frame: &mut Frame,
    area: Rect,
    tree: &Tree,
    state: &mut TreeState<NodeId>,
    options: TreeRenderOptions<'_>,
) -> PaintedTreeRows {
    // Only ordering by cost reads the ranks, so skip copying them otherwise.
    let cost_ranks: HashMap<NodeId, f64> = match options.cost {
        Some(cost) if options.tree_order == TreeOrder::CostDescending => cost.ranks.clone(),
        _ => HashMap::new(),
    };
    let mut reserved = HashMap::new();
    if let Some(cost) = options.cost.filter(|_| !options.row_layout.is_default()) {
        for (id, view) in &cost.rows {
            let is_group = tree
                .get(*id)
                .is_some_and(|node| matches!(node.kind, NodeKind::Container(_)));
            let segments = crate::cost_overlay::segments_for_row(
                view,
                &cost.settings,
                options.hover.node.is_some_and(|hit| hit.id == *id),
                is_group,
            );
            reserved.insert(
                *id,
                usize::from(crate::cost_overlay::segments_width(&segments)) + 1,
            );
        }
    }
    if let Some(hit) = options
        .hover
        .node
        .filter(|hit| hit.line == 0 && !options.row_layout.is_default())
    {
        let actions = applicable_row_actions(tree, hit.id, options.hover.show_management_actions);
        if let Some(strip) = TreeRowActionStrip::for_actions(area, actions.len()) {
            *reserved.entry(hit.id).or_insert(1) +=
                usize::from(list_area(area).right().saturating_sub(strip.area.x)) + 1;
        }
    }
    let layout = RowLayoutBuild {
        settings: options.row_layout,
        slots: RefCell::new(HashMap::new()),
        reserved,
    };
    // Owned so the build context does not borrow `state`, which the widget
    // mutates while the context is still needed for the fallback below.
    let opened_paths = state.opened().clone();
    let base_context = TreeItemBuildContext {
        pane_placeholders: None,
        visibility: options.visibility,
        custom_agent_labels: options.custom_agent_labels,
        layout: Some(&layout),
        elapsed_ms: options.elapsed_ms,
        terminal_activity_elapsed_ms: options.terminal_activity_elapsed_ms,
        current_unix_millis: options.current_unix_millis,
        detection_evidence: options.detection_evidence,
        titles_loading: options.titles_loading,
        recently_created: options.recently_created,
        terminal_activity: options.terminal_activity,
        focused_pane_id: options.focused_pane_id,
        agent_identifiers: options.agent_identifiers,
        agent_models: options.agent_models,
        icons: options.icons,
        workspace_git_statuses: options.workspace_git_statuses,
        show_worktree_branch_line: options.show_worktree_branch_line,
        tree_order: options.tree_order,
        cost_ranks: &cost_ranks,
        cost: options.cost,
        sidebar_density: options.sidebar_density,
        use_stable_glyphs: options.use_stable_glyphs,
        agent_monitoring_mode: options.agent_monitoring_mode,
        attention_progress_reports: options.attention_progress_reports,
        custom_status_rules: options.custom_status_rules,
        screen_observations: options.screen_observations,
        screen_pane_id: options.screen_pane_id,
        icon_motion: options.icon_motion,
        attention_running_indicator: options.attention_running_indicator,
        show_inferred_title_icons: options.show_inferred_title_icons,
        panel_width: list_area(area).width.saturating_add(2),
        opened_paths: &opened_paths,
        sidebar_files: options.sidebar_files,
        chatroom_projects: options.chatroom_projects,
        resources: options.resources,
        panes: options.panes,
        frozen_panes: options.frozen_panes,
        blocking_errors: options.blocking_errors,
        pane_view: options.pane_view,
    };
    let list = list_area(area);
    let (mut items, uncomposed) = compose_render_items(
        tree,
        state,
        base_context,
        list,
        options.show_project_separators,
    );
    let mut title = sidebar_title(
        options.project_name,
        options.project_icon,
        options.show_inferred_title_icons,
        options.is_project_name_loading,
        options.elapsed_ms,
    );
    if let Some(suffix) = options.cost.and_then(|cost| {
        crate::cost_overlay::title_suffix(
            cost,
            options.hover.node.is_some() || options.hover.toolbar_hovered,
        )
    }) {
        title.push_str(&suffix);
    }
    let block = theme::block(options.focused).title(theme::chrome_title(&title));
    frame.render_widget(block, area);

    // Top-level items are siblings under the (unrendered) root group, and
    // `NodeId`s are unique across the whole tree, so duplicate identifiers
    // among them is unreachable.
    let widget = TreeWidget::new(&items)
        .expect("top-level items have unique identifiers")
        .highlight_style(theme::selected_style())
        .subtree_separators(options.show_project_separators)
        .subtree_separator_style(theme::border_style(false));
    frame.render_stateful_widget(widget, list, state);
    if state
        .rendered_rows()
        .any(|(path, _, _)| uncomposed.contains(path))
    {
        // Placeholders keep their composed heights, so the predicted window
        // is the drawn window. Should that invariant ever break, draw the
        // fully composed tree rather than show a blank row.
        debug_assert!(false, "tree render drew an uncomposed placeholder row");
        items = build_tree_items(tree, base_context);
        frame.render_widget(Clear, list);
        let widget = TreeWidget::new(&items)
            .expect("top-level items have unique identifiers")
            .highlight_style(theme::selected_style())
            .subtree_separators(options.show_project_separators)
            .subtree_separator_style(theme::border_style(options.focused));
        frame.render_stateful_widget(widget, list, state);
    }
    let visible_line_count = state.total_line_count();
    let rendered_rows: Vec<(NodeId, u16, u16)>;

    if let Some(presentation_tree) = options.transitions.presentation_tree(options.elapsed_ms) {
        let presentation_items = build_tree_items(
            presentation_tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: options.visibility,
                custom_agent_labels: options.custom_agent_labels,
                layout: Some(&layout),
                elapsed_ms: options.elapsed_ms,
                terminal_activity_elapsed_ms: options.terminal_activity_elapsed_ms,
                current_unix_millis: options.current_unix_millis,
                detection_evidence: options.detection_evidence,
                titles_loading: options.titles_loading,
                recently_created: options.recently_created,
                terminal_activity: options.terminal_activity,
                focused_pane_id: options.focused_pane_id,
                agent_identifiers: options.agent_identifiers,
                // The presentation snapshot may contain an earlier session
                // for this pane ID; never attach current-session evidence to it.
                agent_models: &HashMap::new(),
                icons: options.icons,
                workspace_git_statuses: options.workspace_git_statuses,
                show_worktree_branch_line: options.show_worktree_branch_line,
                tree_order: options.tree_order,
                cost_ranks: &cost_ranks,
                cost: options.cost,
                sidebar_density: options.sidebar_density,
                use_stable_glyphs: options.use_stable_glyphs,
                agent_monitoring_mode: options.agent_monitoring_mode,
                attention_progress_reports: options.attention_progress_reports,
                custom_status_rules: options.custom_status_rules,
                screen_observations: options.screen_observations,
                screen_pane_id: options.screen_pane_id,
                icon_motion: options.icon_motion,
                attention_running_indicator: options.attention_running_indicator,
                show_inferred_title_icons: options.show_inferred_title_icons,
                frozen_panes: &HashSet::new(),
                blocking_errors: options.blocking_errors,
                pane_view: options.pane_view,
                panel_width: list_area(area).width.saturating_add(2),
                opened_paths: state.opened(),
                sidebar_files: options.sidebar_files,
                chatroom_projects: options.chatroom_projects,
                resources: options.resources,
                panes: options.panes,
            },
        );
        let mut presentation_state = copy_tree_state_for_presentation(state);
        frame.render_widget(Clear, list);
        let presentation_widget = TreeWidget::new(&presentation_items)
            .expect("top-level presentation items have unique identifiers")
            .highlight_style(theme::selected_style())
            .subtree_separators(options.show_project_separators)
            .subtree_separator_style(theme::border_style(false));
        frame.render_stateful_widget(presentation_widget, list, &mut presentation_state);
        apply_row_motions(
            frame,
            list,
            &presentation_state,
            options.transitions,
            options.elapsed_ms,
        );
        // The buffer now holds the presentation tree's rows (rendered just
        // above, after the `Clear`), not the authoritative tree's -- this
        // pass must therefore key off the presentation flattening/state too.
        // Using the authoritative `flattened_items`/`state` here would look
        // up the selected node's row in a layout that isn't the one actually
        // on screen, painting the highlight over a different (wrong) row
        // whenever the two trees' row counts differ above the selection,
        // exactly the add/remove-in-flight case this frame exists for.
        paint_selected_row(frame, list, &presentation_state);
        rendered_rows = collect_rendered_rows(&presentation_state);
    } else {
        apply_row_motions(frame, list, state, options.transitions, options.elapsed_ms);
        // Keep the selected-node visual independent from `TreeState`'s
        // full-path comparison. Snapshot reconciliation normally maintains
        // that path, but this final cell-level pass also protects the row
        // during width changes the tree widget's own highlight pass doesn't
        // fully repaint (see the function's own doc comment).
        paint_selected_row(frame, list, state);
        rendered_rows = collect_rendered_rows(state);
    }

    let mut painted = PaintedTreeRows::capture(state, area, &options);
    if !options.row_layout.is_default() {
        let mut slots = layout.slots.into_inner();
        slots.retain(|id, _| painted.rows.iter().any(|(hit, _)| hit.id == *id));
        painted.layout_slots = Some(slots);
    }
    draw_scrollbar(frame, area, visible_line_count, state);

    // A row that is sliding into or out of place is not a stable hover target.
    let hovered = options
        .hover
        .node
        .filter(|hit| {
            hit.line == 0
                && options
                    .transitions
                    .row_motion(hit.id, options.elapsed_ms)
                    .is_none()
        })
        .and_then(|mut hit| {
            hit.row = rendered_rows.iter().find(|(id, _, _)| *id == hit.id)?.1;
            Some(hit)
        });
    if let Some(hit) = hovered {
        // The whole item gets the highlight, like the selection does: the
        // action buttons alone would otherwise tint only the row's right end.
        if let Some((_, first_row, height)) = rendered_rows.iter().find(|(id, _, _)| *id == hit.id)
        {
            paint_highlight_rows(frame, list, *first_row, *height);
        }
    }
    if let Some(cost) = options.cost {
        draw_cost_indicators(
            frame,
            area,
            tree,
            &rendered_rows,
            cost,
            &options,
            visible_line_count > usize::from(list.height),
        );
    }
    if let Some(hit) = hovered {
        let actions = applicable_row_actions(tree, hit.id, options.hover.show_management_actions);
        if painted
            .rows
            .iter()
            .any(|(row, _)| row.id == hit.id && row.row == hit.row && row.line == 0)
        {
            painted.action = TreeRowActionStrip::for_actions(area, actions.len())
                .map(|strip| (hit, strip, actions));
        }
        draw_row_actions(
            frame,
            area,
            hit.row,
            applicable_row_actions(tree, hit.id, options.hover.show_management_actions),
            options.icons,
            options.use_stable_glyphs,
        );
    }
    if let Some(rule) = toolbar_rule_area(area) {
        crate::section_frame::render_rule(frame, rule, None, options.focused);
    }
    if is_toolbar_visible(options.focused, options.hover.toolbar_hovered) {
        draw_toolbar(
            frame,
            area,
            (options.toolbar_layout, options.visibility.is_some()),
            options.hover.toolbar_action,
            options.hover.pending_toolbar,
            options.terminal_activity_elapsed_ms,
            ToolbarPaintContext {
                icons: options.icons,
                profiles: options.custom_toolbar_profiles.unwrap_or(&[]),
                selected: options.custom_toolbar_selected,
                pending: options.custom_toolbar_pending,
            },
        );
    }
    painted
}

/// Applies the selected-row palette across every list cell, including empty
/// trailing cells. The tree widget already handles ordinary selection, but a
/// final `NodeId`-based pass keeps the highlight whole during width changes
/// and snapshot-presentation frames where an item's old and new ancestry
/// differ.
fn paint_selected_row(frame: &mut Frame, list: Rect, state: &TreeState<NodeId>) {
    let Some(selected_node_id) = state.selected().last().copied() else {
        return;
    };
    let Some((_, first_row, height)) = state.rendered_rows().find(|(identifier, _, _)| {
        identifier
            .last()
            .is_some_and(|node_id| *node_id == selected_node_id)
    }) else {
        return;
    };

    paint_highlight_rows(frame, list, first_row, height);
}

/// Paints the selected-row palette across `height` complete list rows
/// starting at `first_row`, including empty trailing cells.
fn paint_highlight_rows(frame: &mut Frame, list: Rect, first_row: u16, height: u16) {
    let buffer = frame.buffer_mut();
    for row in first_row..first_row.saturating_add(height).min(list.bottom()) {
        buffer.set_style(
            Rect::new(list.x, row, list.width, 1),
            theme::selected_style(),
        );

        // `Buffer::set_style` intentionally leaves unmaterialized cells empty.
        // Crossterm consequently has no character on which to emit that new
        // background, leaving the selection visibly clipped at the label's old
        // extent. Materialize only the blank tail, after every actual glyph, so
        // UTF-8 icon continuation cells retain ratatui's normal width handling.
        let trailing_start = (list.x..list.right())
            .rev()
            .find(|column| !buffer[(*column, row)].symbol().trim().is_empty())
            .map_or(list.x, |column| column.saturating_add(1));
        if trailing_start < list.right() {
            buffer.set_string(
                trailing_start,
                row,
                " ".repeat(usize::from(list.right() - trailing_start)),
                theme::selected_style(),
            );
        }
    }
}

/// The rows the tree widget actually painted, as (node, first row, height).
fn collect_rendered_rows(state: &TreeState<NodeId>) -> Vec<(NodeId, u16, u16)> {
    state
        .rendered_rows()
        .filter_map(|(identifier, first_row, height)| {
            identifier.last().map(|id| (*id, first_row, height))
        })
        .collect()
}

/// Columns at the left of a row that the cost strip never covers, so the
/// agent icon and the start of the title stay readable.
const COST_STRIP_MIN_TITLE_COLUMNS: u16 = 12;

/// Draws the configured spend indicators over every visible row. On the
/// hovered row the strip ends just left of the action buttons; elsewhere it
/// ends at the list's right edge (one column short when a scrollbar is shown).
fn draw_cost_indicators(
    frame: &mut Frame,
    area: Rect,
    tree: &Tree,
    rendered_rows: &[(NodeId, u16, u16)],
    cost: &crate::cost_tracker::CostOverlay,
    options: &TreeRenderOptions<'_>,
    has_scrollbar: bool,
) {
    let list = list_area(area);
    for (id, first_row, _) in rendered_rows {
        if *first_row < list.y || *first_row >= list.bottom() {
            continue;
        }
        if options
            .transitions
            .row_motion(*id, options.elapsed_ms)
            .is_some()
        {
            continue;
        }
        let (Some(node), Some(view)) = (tree.get(*id), cost.rows.get(id)) else {
            continue;
        };
        let is_group = matches!(node.kind, NodeKind::Container(_));
        let hover_hit = options.hover.node.filter(|hit| hit.id == *id);
        let mut segments = crate::cost_overlay::segments_for_row(
            view,
            &cost.settings,
            hover_hit.is_some(),
            is_group,
        );
        if !is_group {
            if let Some(medal) = cost.medals.get(id) {
                let icon = match medal {
                    crate::cost_tracker::SpendingMedal::Gold => {
                        options.icons.glyph(IconTarget::SpendingMedalGold)
                    }
                    crate::cost_tracker::SpendingMedal::Silver => {
                        options.icons.glyph(IconTarget::SpendingMedalSilver)
                    }
                    crate::cost_tracker::SpendingMedal::Bronze => {
                        options.icons.glyph(IconTarget::SpendingMedalBronze)
                    }
                };
                segments.push(crate::cost_overlay::Segment {
                    text: icon.to_owned(),
                    color: ratatui::style::Color::Reset,
                    is_bold: false,
                });
            }
        }
        if segments.is_empty() {
            continue;
        }
        let right_edge = match hover_hit.filter(|hit| hit.line == 0) {
            Some(_) => {
                let actions =
                    applicable_row_actions(tree, *id, options.hover.show_management_actions);
                match TreeRowActionStrip::for_actions(area, actions.len()) {
                    // One blank column keeps the strip off the first button;
                    // it is cleared here so no title glyph survives in it.
                    Some(strip) => {
                        let gap = strip.area.x.saturating_sub(1);
                        if gap >= list.x {
                            let buffer = frame.buffer_mut();
                            let background = buffer[(gap, *first_row)].bg;
                            let cell = &mut buffer[(gap, *first_row)];
                            cell.reset();
                            cell.set_symbol(" ").set_bg(background);
                        }
                        gap
                    }
                    None => list.right(),
                }
            }
            None => list.right().saturating_sub(u16::from(has_scrollbar)),
        };
        crate::cost_overlay::draw_segments(
            frame.buffer_mut(),
            *first_row,
            list.x.saturating_add(COST_STRIP_MIN_TITLE_COLUMNS),
            right_edge,
            &segments,
        );
    }
}

/// Copies interaction state into a throwaway renderer for the previous tree.
/// The authoritative `TreeState` is still rendered against the new tree first,
/// so hit testing and keyboard navigation never target a departing ghost row.
fn copy_tree_state_for_presentation(state: &TreeState<NodeId>) -> TreeState<NodeId> {
    let mut presentation_state = TreeState::default();
    for identifier in state.opened() {
        presentation_state.open(identifier.clone());
    }
    presentation_state.select(state.selected().to_vec());
    presentation_state.set_item_offset(state.get_offset());
    presentation_state
}

/// Moves complete rendered rows at the buffer-cell level. Transforming after
/// `tui-tree-widget` draws keeps indentation, selection background, activity
/// icons, titles, and wide glyph continuation cells together as one row.
fn apply_row_motions(
    frame: &mut Frame,
    list: Rect,
    state: &TreeState<NodeId>,
    transitions: &TreeTransitions,
    elapsed_ms: u128,
) {
    let mut row_cells = Vec::with_capacity(usize::from(list.width));
    for (identifier, first_row, height) in state.rendered_rows() {
        let Some(node_id) = identifier.last().copied() else {
            continue;
        };
        let Some(motion) = transitions.row_motion(node_id, elapsed_ms) else {
            continue;
        };
        for row in first_row..first_row.saturating_add(height).min(list.bottom()) {
            translate_row_left(frame, list, row, motion, &mut row_cells);
        }
    }
}

/// Applies one already-sampled transform without re-rendering or flattening.
fn translate_row_left(
    frame: &mut Frame,
    list: Rect,
    row: u16,
    motion: TreeRowMotion,
    cells: &mut Vec<ratatui::buffer::Cell>,
) {
    if motion.left_offset == 0 && !motion.is_dimmed {
        return;
    }

    let buffer = frame.buffer_mut();
    // Collect cells once, in order, then rewrite in-place after transformation.
    cells.clear();
    cells.extend((list.x..list.right()).map(|column| {
        let mut cell = buffer[(column, row)].clone();
        if motion.is_dimmed {
            cell.set_style(Style::new().add_modifier(Modifier::DIM));
        }
        cell
    }));
    // Clear the row first.
    for column in list.x..list.right() {
        buffer[(column, row)].reset();
    }
    // Write transformed cells back at offset position.
    for (source_index, cell) in cells.iter().cloned().enumerate() {
        let Ok(source_column_offset) = u16::try_from(source_index) else {
            break;
        };
        if source_column_offset < motion.left_offset {
            continue;
        }
        let destination_column = list
            .x
            .saturating_add(source_column_offset - motion.left_offset);
        if destination_column < list.right() {
            buffer[(destination_column, row)] = cell;
        }
    }
}

/// Footer actions stay visible whenever the tree has keyboard focus, or while
/// the pointer is over the footer itself.
fn is_toolbar_visible(tree_focused: bool, toolbar_hovered: bool) -> bool {
    // The persisted setting is copied into this thread-local before every
    // composed frame, keeping drawing and hit testing on the same geometry.
    TREE_TOOLBAR_ALWAYS_VISIBLE.with(|always| always.get()) || tree_focused || toolbar_hovered
}

/// Produces the compact left-panel title from Ilium's product name and the
/// project-local metadata. The self-hosting case uses the requested squared
/// mark instead of the visually redundant `Ilium: Ilium`.
pub fn sidebar_title(
    project_name: Option<&str>,
    project_icon: Option<&str>,
    show_inferred_title_icons: bool,
    is_project_name_loading: bool,
    elapsed_ms: u128,
) -> String {
    match project_name {
        Some("Ilium") => "Ilium²".to_string(),
        Some(project_name) => format!(
            "Ilium: {}",
            title_with_optional_icon(project_name, project_icon, show_inferred_title_icons)
        ),
        None if is_project_name_loading => {
            let frame_index = (elapsed_ms / SPINNER_FRAME_MS) as usize % SPINNER_FRAMES.len();
            format!("Ilium: {}", SPINNER_FRAMES[frame_index])
        }
        None => "Ilium".to_string(),
    }
}

#[cfg(test)]
mod project_title_tests {
    use super::sidebar_title;

    #[test]
    fn sidebar_title_includes_project_name_or_uses_the_self_hosting_mark() {
        assert_eq!(sidebar_title(None, None, false, false, 0), "Ilium");
        assert_eq!(
            sidebar_title(Some("Money"), None, false, false, 0),
            "Ilium: Money"
        );
        assert_eq!(
            sidebar_title(Some("Money"), Some("💸"), true, false, 0),
            "Ilium: 💸 Money"
        );
        assert_eq!(
            sidebar_title(Some("Ilium"), Some("🧪"), true, false, 0),
            "Ilium²"
        );
        assert_eq!(sidebar_title(None, None, false, true, 0), "Ilium: ⠋");
    }
}

/// Draws a vertical scrollbar along the list's right edge, but only once
/// the tree actually has more rows than fit -- a tree that fits entirely on
/// screen has nothing to scroll, so the track would just be a distracting,
/// always-full bar.
fn draw_scrollbar(frame: &mut Frame, area: Rect, total_rows: usize, state: &TreeState<NodeId>) {
    let list = list_area(area);
    if total_rows <= usize::from(list.height) {
        return;
    }
    let mut scrollbar_state = ScrollbarState::new(total_rows)
        .position(state.first_visible_line())
        .viewport_content_length(usize::from(list.height));
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("│"))
        .style(theme::border_style(false));
    frame.render_stateful_widget(scrollbar, list, &mut scrollbar_state);
}

/// Draws the edit/up/down/close/retitle controls over the hovered tree
/// row's trailing cells, left to right -- only those present in `actions`
/// (see `applicable_row_actions`), so e.g. a group or editor row never
/// shows the retitle glyph it has no title-inference worker to back.
fn draw_row_actions(
    frame: &mut Frame,
    area: Rect,
    row: u16,
    actions: &[TreeRowAction],
    icons: &IconSettings,
    use_stable_glyphs: bool,
) {
    // `row` is a hover hit-test result cached from a previous frame (see
    // `App`'s hover tracking); it can outlive a terminal resize that shrank
    // the tree panel before the next mouse-move refreshes it. Indexing the
    // buffer with a stale row that now falls outside the panel would panic,
    // so bail out exactly like `row_action_at`'s own bounds check does.
    let list = list_area(area);
    if row < list.y || row >= list.bottom() {
        return;
    }
    let Some(action_strip) = TreeRowActionStrip::for_actions(area, actions.len()) else {
        return;
    };
    let style = theme::selected_style().add_modifier(Modifier::BOLD);
    action_strip.draw(
        frame.buffer_mut(),
        row,
        actions,
        style,
        icons,
        use_stable_glyphs,
    );
}

/// Glyph settings plus the custom-agent data the toolbar needs to paint its buttons.
#[derive(Clone, Copy)]
struct ToolbarPaintContext<'a> {
    icons: &'a IconSettings,
    profiles: &'a [ilium_core::custom_agent::CustomAgentProfile],
    selected: Option<&'a str>,
    pending: Option<&'a HashSet<String>>,
}

/// Draws the five creation buttons plus a caption row naming whichever one
/// the pointer currently sits over. Every button keeps its own accent color
/// at all times (so the five read as distinct actions on sight, not one
/// repeated shape); the hovered button additionally brightens and bolds to
/// confirm exactly what a click would do before it happens.
fn draw_toolbar(
    frame: &mut Frame,
    area: Rect,
    layout_and_filter: (&crate::tree_toolbar_layout::TreeToolbarLayout, bool),
    hovered: Option<TreeToolbarAction>,
    pending: u16,
    spinner_elapsed_ms: u128,
    custom: ToolbarPaintContext<'_>,
) {
    let (layout, filter_active) = layout_and_filter;
    let toolbar = toolbar_area(area);
    let caption_row = Rect::new(toolbar.x, toolbar.y + 1, toolbar.width, 1);

    for (action, button_area) in configured_toolbar_button_rects(area, layout) {
        let is_hovered = hovered == Some(action);
        let custom_profile = action
            .custom_profile_id(layout)
            .and_then(|id| custom.profiles.iter().find(|profile| profile.id == id));
        let custom_selected =
            custom_profile.is_some_and(|profile| custom.selected == Some(profile.id.as_str()));
        let style = if is_hovered
            || custom_selected
            || (filter_active && action == TreeToolbarAction::ActivityFilter)
        {
            Style::new()
                .fg(theme::accent_fg())
                .bg(action.accent())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(action.accent())
        };
        let custom_pending = custom_profile
            .is_some_and(|profile| custom.pending.is_some_and(|ids| ids.contains(&profile.id)));
        let glyph = if pending & action.pending_bit() != 0 || custom_pending {
            let frame_index =
                (spinner_elapsed_ms / SPINNER_FRAME_MS) as usize % SPINNER_FRAMES.len();
            SPINNER_FRAMES[frame_index].to_string()
        } else if let Some(profile) = custom_profile {
            profile.icon.clone()
        } else {
            action.glyph(custom.icons).to_string()
        };
        let button = Paragraph::new(Line::from(Span::styled(format!(" {glyph} "), style)));
        frame.render_widget(button, button_area);
    }

    if let Some(action) = hovered {
        let description = match action.custom_profile_id(layout) {
            Some(id) => custom
                .profiles
                .iter()
                .find(|profile| profile.id == id)
                .map_or_else(
                    || action.description().to_owned(),
                    |profile| profile.name.clone(),
                ),
            None => action.description().to_owned(),
        };
        let caption = Paragraph::new(Line::from(Span::styled(
            format!(" {description}"),
            Style::new()
                .fg(action.accent())
                .add_modifier(Modifier::BOLD),
        )));
        frame.render_widget(caption, caption_row);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn custom_tree_row_layout_blocking_warning_is_clipped_and_keeps_tooltip() {
        use crate::status_icons::{StatusSlot, TooltipContent};
        for element in [TreeRowElement::Activity, TreeRowElement::Title] {
            let area = Rect::new(0, 0, 20, 4);
            let error = TooltipContent {
                title: "Cannot start agent".into(),
                body: "Admission failed".into(),
                reason: None,
            };
            let mut rows = PaintedTreeRows {
                list: area,
                area,
                toolbar: false,
                rows: vec![(
                    TreeNodeHit {
                        id: ROOT_ID,
                        row: 1,
                        line: 0,
                    },
                    2,
                )],
                monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                layout_slots: Some(HashMap::from([(ROOT_ID, vec![(element, 6, 1)])])),
                blocking_error_display: Default::default(),
                values: vec![PaintedRowValues {
                    node_id: ROOT_ID,
                    status: [None, None, Some(error.clone())],
                    worktree: None,
                    cost_title: String::new(),
                    cost_card: None,
                }],
                cost_option: Default::default(),
                selected_node: None,
                action: None,
                _metadata: None,
            };
            let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
            terminal
                .draw(|frame| {
                    frame.buffer_mut()[(9, 1)].set_symbol("X");
                    rows.paint_blocking_errors(frame, &HashSet::from([ROOT_ID]));
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(8, 1)].symbol(), "⚠");
            assert_eq!(buffer[(9, 1)].symbol(), "X");
            let (_, slot, anchor) = rows.status_at(Position::new(8, 1)).unwrap();
            assert_eq!(slot, StatusSlot::Now);
            assert_eq!(anchor, Position::new(8, 1));
            assert_eq!(rows.status_tooltip(ROOT_ID, slot), Some(&error));
        }
    }
    #[test]
    fn blocking_caution_preserves_identity_and_owns_the_hovered_status_cell() {
        use crate::agent_monitoring::AgentMonitoringMode;
        use crate::status_icons::{StatusSlot, TooltipContent};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        for mode in [AgentMonitoringMode::Normal, AgentMonitoringMode::Attention] {
            for has_objective in [false, true] {
                let area = Rect::new(0, 0, 40, 4);
                let error = TooltipContent {
                    title: "Cannot start agent".into(),
                    body: "Repository admission failed".into(),
                    reason: None,
                };
                let mut rows = PaintedTreeRows {
                    list: area,
                    area,
                    toolbar: false,
                    rows: vec![(
                        TreeNodeHit {
                            id: ROOT_ID,
                            row: 1,
                            line: 0,
                        },
                        2,
                    )],
                    monitoring_mode: mode,
                    layout_slots: None,
                    blocking_error_display: Default::default(),
                    values: vec![PaintedRowValues {
                        node_id: ROOT_ID,
                        status: [
                            None,
                            has_objective.then(|| error.clone()),
                            Some(error.clone()),
                        ],
                        worktree: None,
                        cost_title: String::new(),
                        cost_card: None,
                    }],
                    cost_option: Default::default(),
                    selected_node: None,
                    action: None,
                    _metadata: None,
                };
                let mut terminal = Terminal::new(TestBackend::new(40, 4)).unwrap();
                let frame = terminal
                    .draw(|frame| {
                        frame.buffer_mut()[(2, 1)].set_symbol("◆");
                        rows.paint_blocking_errors(frame, &HashSet::from([ROOT_ID]));
                    })
                    .unwrap();
                assert_eq!(frame.buffer[(2, 1)].symbol(), "◆");
                let column = (0..40)
                    .find(|column| frame.buffer[(*column, 1)].symbol() == "⚠")
                    .expect("blocking failure must have a visible caution");
                let (node_id, slot, anchor) = rows.status_at(Position::new(column, 1)).unwrap();
                assert_eq!((node_id, slot), (ROOT_ID, StatusSlot::Now));
                assert_eq!(anchor, Position::new(column, 1));
                assert_eq!(rows.status_tooltip(ROOT_ID, slot), Some(&error));
            }
        }
    }
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    use super::*;

    /// The widest strip a row can show: every one of the seven actions.
    const ROW_ACTION_COUNT: u16 = 7;
    const ROW_ACTION_TOTAL_WIDTH: u16 = ROW_ACTION_WIDTH * ROW_ACTION_COUNT;

    /// Screen column of `action`'s first cell in the row's compact,
    /// right-aligned action strip.
    fn action_x(
        tree: &Tree,
        id: NodeId,
        area: Rect,
        action: TreeRowAction,
        show_management_actions: bool,
    ) -> u16 {
        let actions = applicable_row_actions(tree, id, show_management_actions);
        let index = actions
            .iter()
            .position(|candidate| *candidate == action)
            .expect("the action applies to this row");
        list_area(area).right() - ROW_ACTION_WIDTH * actions.len() as u16
            + index as u16 * ROW_ACTION_WIDTH
    }
    use crate::terminal_activity::{
        TERMINAL_ACTIVITY_FAST_FRAME_MS, TERMINAL_ACTIVITY_SLOW_FRAME_MS,
    };
    use ilium_core::GoalState;

    #[test]
    fn pending_toolbar_button_renders_a_braille_frame_instead_of_its_icon() {
        let area = Rect::new(0, 0, 60, 8);
        let (action, button) = toolbar_button_rects(area)
            .into_iter()
            .find(|(action, _)| matches!(action, TreeToolbarAction::Agent(_)))
            .expect("agent button exists");
        let render_cell = |pending: u16, elapsed_ms: u128| {
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            terminal
                .draw(|frame| {
                    draw_toolbar(
                        frame,
                        area,
                        (&Default::default(), false),
                        None,
                        pending,
                        elapsed_ms,
                        ToolbarPaintContext {
                            icons: &IconSettings::default(),
                            profiles: &[],
                            selected: None,
                            pending: None,
                        },
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let mut text = String::new();
            for x in button.x..button.x + button.width {
                text.push_str(buffer[(x, button.y)].symbol());
            }
            text
        };
        let idle = render_cell(0, 0);
        assert!(
            !idle.chars().any(|c| SPINNER_FRAMES.contains(&c)),
            "{idle:?}"
        );
        let first = render_cell(action.pending_bit(), 0);
        let later = render_cell(action.pending_bit(), SPINNER_FRAME_MS * 3);
        assert!(
            first.chars().any(|c| SPINNER_FRAMES.contains(&c)),
            "{first:?}"
        );
        assert!(
            later.chars().any(|c| SPINNER_FRAMES.contains(&c)),
            "{later:?}"
        );
        assert_ne!(first, later, "the spinner animates between frames");
    }

    #[test]
    fn painted_row_targets_remain_bound_to_original_rows_and_action_strip() {
        let first = TreeNodeHit {
            id: NodeId(41),
            row: 3,
            line: 0,
        };
        let second = TreeNodeHit {
            id: NodeId(42),
            row: 5,
            line: 1,
        };
        let area = Rect::new(0, 0, 40, 10);
        let actions = &[TreeRowAction::Close];
        let strip = TreeRowActionStrip::for_actions(area, actions.len()).unwrap();
        let painted = PaintedTreeRows {
            list: list_area(area),
            area,
            toolbar: false,
            _metadata: None,
            rows: vec![(first, 4), (second, 5)],
            monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
            layout_slots: None,
            blocking_error_display: Default::default(),
            values: Vec::new(),
            action: Some((first, strip, actions)),
            cost_option: Default::default(),
            selected_node: Some(first.id),
        };
        assert_eq!(painted.node_at(Position::new(1, 3)), Some(first));
        assert_eq!(painted.node_at(Position::new(1, 4)), None);
        assert_eq!(painted.node_at(Position::new(1, 5)), Some(second));
        assert!(painted.status_at(Position::new(5, 5)).is_none());
        assert_eq!(
            painted.action_at(Position::new(strip.area.x, 3)),
            Some((first, TreeRowAction::Close))
        );
        assert!(painted.action_at(Position::new(strip.area.x, 5)).is_none());
        assert!(painted
            .toolbar_at(Position::new(1, 0), &Default::default())
            .is_none());
    }

    #[test]
    fn stopped_agent_tree_row_keeps_recovery_indicator_in_normal_and_attention_modes() {
        use crate::agent_monitoring::{AgentMonitoringMode, AttentionRunningIndicator};

        let icons = IconSettings::default();
        let identifiers = AgentIdentifierSettings::default();
        for class in [AgentClass::Codex, AgentClass::Claude] {
            for (mode, stable) in [
                (AgentMonitoringMode::Normal, false),
                (AgentMonitoringMode::Attention, false),
                (AgentMonitoringMode::Normal, true),
                (AgentMonitoringMode::Attention, true),
            ] {
                let status = PaneStatus::AgentUnavailable(Box::new(ilium_core::AgentRecovery {
                    last_known_state: ilium_core::AgentState::from_activity(
                        class.clone(),
                        AgentActivity::Working,
                        None,
                    ),
                    process: ilium_core::AgentProcessKey {
                        class: class.clone(),
                        process_id: 42,
                        started_at_unix_seconds: 1,
                    },
                    availability: ilium_core::AgentAvailability::Exited(
                        ilium_core::AgentExitOutcome::ExitCode(42),
                    ),
                    signal_name: None,
                    session_id: Some("synthetic-retained-session".to_string()),
                    last_prompt: Some("retained authored text".to_string()),
                    previous_exact_prompt: None,
                    latest_prompt_unavailable: false,
                }));
                let line = pane_label_with_icons(
                    &status,
                    "Recover authored work",
                    PaneLabelContext {
                        elapsed_ms: 0,
                        is_title_loading: false,
                        terminal_activity_phase: None,
                        agent_identifiers: &identifiers,
                        agent_model: None,
                        icons: &icons,
                        editor_filename: None,
                        progress: &[],
                        has_scheduled_input: false,
                        use_stable_glyphs: stable,
                        agent_monitoring_mode: mode,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        supplementary: Default::default(),
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        activity_stale: None,
                        attention_running_indicator: AttentionRunningIndicator::Off,
                    },
                );
                let marker = icons.glyph_for_display(IconTarget::AgentUnavailable, stable);
                assert_eq!(line.spans[2].content.trim_end(), marker);
                let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
                terminal
                    .draw(|frame| {
                        frame.render_widget(ratatui::widgets::Paragraph::new(line), frame.area());
                    })
                    .unwrap();
                let rendered: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(
                    rendered.contains(marker),
                    "{class:?} {mode:?} stable={stable}"
                );
                assert!(rendered.contains("Recover authored work [unavailable]"));
                assert!(status.agent_state().is_none());
            }
        }
    }

    /// Where every pane title starts in Custom mode: the identity column and
    /// the one status slot, whatever the slot shows.
    const CUSTOM_TITLE_OFFSET: usize =
        NODE_ICON_COLUMN_WIDTH + crate::status_icons::OBJECTIVE_COLUMN_WIDTH;

    /// A Custom-mode pane row built from engine facts, the way the live tree
    /// builds one from its render context.
    fn custom_pane_label(
        situation: &ilium_core::status_rule_expression::DemoSituation,
        rules: &ilium_core::status_rule_expression::StatusRules,
        elapsed_ms: u128,
        motion: crate::config::MotionLevel,
    ) -> Line<'static> {
        let icons = IconSettings::default();
        let identifiers = AgentIdentifierSettings::default();
        pane_label_with_icons(
            &situation.status,
            "Title",
            PaneLabelContext {
                elapsed_ms,
                is_title_loading: false,
                terminal_activity_phase: situation.shell_output.map(|phase| match phase {
                    ShellOutputPhase::Fast => TerminalActivityPhase::Fast,
                    ShellOutputPhase::Slow => TerminalActivityPhase::Slow,
                }),
                agent_identifiers: &identifiers,
                agent_model: None,
                icons: &icons,
                editor_filename: None,
                progress: &situation.progress,
                has_scheduled_input: situation.scheduled_input,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Custom,
                attention_progress_reports: true,
                custom_status_rules: Some(rules),
                supplementary: situation.supplementary,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: motion,
                activity_stale: situation.activity_stale,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::Off,
            },
        )
    }

    /// A bare synthetic pane with no monitors, schedule or observations.
    fn bare_situation(status: PaneStatus) -> ilium_core::status_rule_expression::DemoSituation {
        ilium_core::status_rule_expression::DemoSituation {
            name: "bare",
            status,
            progress: vec![],
            scheduled_input: false,
            shell_output: None,
            activity_stale: Some(false),
            supplementary: Default::default(),
            screen: "",
            default_rule: None,
        }
    }

    /// The custom slot's glyph (the padded third span, trimmed).
    fn custom_slot_glyph(line: &Line<'static>) -> String {
        line.spans[2].content.trim_end().to_owned()
    }

    /// Assert the title starts at the same terminal cell in the span model
    /// and in a rendered buffer.
    fn assert_custom_title_offset(line: &Line<'static>, context: &str) {
        let slot_width = line.spans[..3]
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum::<usize>();
        assert_eq!(slot_width, CUSTOM_TITLE_OFFSET, "{context}: span widths");
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(ratatui::widgets::Paragraph::new(line.clone()), frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let title_column = u16::try_from(CUSTOM_TITLE_OFFSET).unwrap();
        // Some states decorate the title (an unread result brackets it), so
        // compare with the title span's own first grapheme.
        let title_start = line.spans[3]
            .content
            .graphemes(true)
            .next()
            .expect("the title span is not empty");
        assert_eq!(
            buffer[(title_column, 0)].symbol(),
            title_start,
            "{context}: rendered title column"
        );
    }

    #[test]
    fn custom_mode_keeps_every_default_visual_and_pane_kind_at_one_title_offset() {
        use ilium_core::status_rule_expression::{
            default_rules, demo_situations, AllOf, Condition, ConditionTerm, Rule, StatusRules,
            StatusVisual, VisualKind, VisualStyle,
        };

        let rules = default_rules();
        let icons = IconSettings::default();
        let mut visual_kinds_seen = HashSet::new();
        // Every shipped demo situation, which together select every enabled
        // default rule: moon progress frames, the spinner, the loop, built-in
        // icons, an unavailable agent, a plain shell.
        for situation in demo_situations() {
            let line = custom_pane_label(&situation, &rules, 0, crate::config::MotionLevel::Full);
            assert_custom_title_offset(&line, situation.name);
            let Some(rule_id) = situation.default_rule else {
                assert_eq!(custom_slot_glyph(&line), "", "{}", situation.name);
                continue;
            };
            let rule = rules
                .rules
                .iter()
                .find(|rule| rule.id == rule_id)
                .expect("the demo names a shipped rule");
            let expected = crate::status_rule_visual::visual_span(
                &rule.then,
                &icons,
                false,
                0,
                crate::config::MotionLevel::Full,
                crate::status_rule_visual::ProgressCue::from_monitors(&situation.progress),
            );
            assert_eq!(
                custom_slot_glyph(&line),
                expected.content.trim_end(),
                "{}",
                situation.name
            );
            assert_eq!(line.spans[2].style, expected.style, "{}", situation.name);
            visual_kinds_seen.insert(std::mem::discriminant(&rule.then.kind));
        }
        for kind in [
            VisualKind::BuiltIn(String::new()),
            VisualKind::BrailleAnimation {
                preset: String::new(),
                frames_per_second: 1,
            },
            VisualKind::ProgressFrames { frames: vec![] },
        ] {
            assert!(
                visual_kinds_seen.contains(&std::mem::discriminant(&kind)),
                "the demo situations must exercise {kind:?}"
            );
        }

        // Pane kinds the rules leave blank (no default targets them, no
        // fallback) still reserve the slot.
        for status in [
            PaneStatus::Editor { dirty: true },
            PaneStatus::Editor { dirty: false },
            PaneStatus::Board,
            PaneStatus::PlainShell,
        ] {
            let line = custom_pane_label(
                &bare_situation(status.clone()),
                &rules,
                0,
                crate::config::MotionLevel::Full,
            );
            assert_custom_title_offset(&line, &format!("{status:?}"));
            assert_eq!(custom_slot_glyph(&line), "", "{status:?}");
        }

        // Visual kinds the defaults do not ship, including two-cell frames
        // and a deliberately hidden icon, through a one-rule set.
        let one_rule = |kind: VisualKind| StatusRules {
            version: rules.version,
            defaults_version: rules.defaults_version,
            rules: vec![Rule {
                id: "always".to_owned(),
                name: "Always".to_owned(),
                enabled: true,
                any_of: vec![AllOf {
                    all_of: vec![ConditionTerm {
                        condition: Condition::Always,
                        negated: false,
                    }],
                }],
                then: StatusVisual {
                    kind,
                    style: VisualStyle {
                        color: Some("#ff8800".to_owned()),
                        bold: true,
                        dim: false,
                        pulse: false,
                    },
                },
            }],
            fallback: None,
        };
        let editor = bare_situation(PaneStatus::Editor { dirty: true });
        for (kind, expected_glyph) in [
            (VisualKind::Hidden, ""),
            (VisualKind::Glyph("!".to_owned()), "!"),
            (VisualKind::Glyph("🌕".to_owned()), "🌕"),
            (
                VisualKind::FrameAnimation {
                    frames: vec!["🌑".to_owned(), "🌓".to_owned(), "🌕".to_owned()],
                    frames_per_second: 4,
                    ping_pong: true,
                },
                "🌑",
            ),
            (
                VisualKind::ProgressFrames {
                    frames: vec!["▁".to_owned(), "▄".to_owned(), "█".to_owned()],
                },
                "▁",
            ),
            (
                VisualKind::BrailleAnimation {
                    preset: "bar-fill".to_owned(),
                    frames_per_second: 8,
                },
                "⡀",
            ),
        ] {
            let line = custom_pane_label(
                &editor,
                &one_rule(kind.clone()),
                0,
                crate::config::MotionLevel::Full,
            );
            assert_custom_title_offset(&line, &format!("{kind:?}"));
            assert_eq!(custom_slot_glyph(&line), expected_glyph, "{kind:?}");
            if !expected_glyph.is_empty() {
                assert_eq!(line.spans[2].style.fg, Some(Color::Rgb(0xff, 0x88, 0x00)));
                assert!(line.spans[2].style.add_modifier.contains(Modifier::BOLD));
            }
        }
    }

    /// Every default visual (enabled or not), every frame family and every
    /// Braille preset keeps the title at one offset on every frame and pulse
    /// phase, at every motion level, with measured, unmeasured and unsteady
    /// progress monitors.
    #[test]
    fn custom_mode_keeps_every_default_visual_aligned_on_every_frame_and_motion_level() {
        use crate::config::MotionLevel;
        use crate::status_rule_visual::{BRAILLE_PRESETS, FRAME_FAMILIES};
        use ilium_core::status_rule_expression::{
            default_rules, demo_situations, AllOf, Condition, ConditionTerm, Rule, StatusRules,
            StatusVisual, VisualKind, VisualStyle,
        };

        let defaults = default_rules();
        let mut visuals: Vec<(String, StatusVisual)> = defaults
            .rules
            .iter()
            .map(|rule| (rule.id.clone(), rule.then.clone()))
            .chain(
                defaults
                    .fallback
                    .iter()
                    .map(|visual| ("fallback".to_owned(), visual.clone())),
            )
            .collect();
        let pulsing = VisualStyle {
            color: Some("accent".to_owned()),
            bold: true,
            dim: false,
            pulse: true,
        };
        visuals.extend(FRAME_FAMILIES.iter().map(|family| {
            (
                family.name.to_owned(),
                StatusVisual {
                    kind: family.visual_kind(),
                    style: pulsing.clone(),
                },
            )
        }));
        visuals.extend(BRAILLE_PRESETS.iter().map(|(name, _)| {
            (
                (*name).to_owned(),
                StatusVisual {
                    kind: VisualKind::BrailleAnimation {
                        preset: (*name).to_owned(),
                        frames_per_second: 8,
                    },
                    style: pulsing.clone(),
                },
            )
        }));

        // Pane situations: no monitor (unmeasured), every demo monitor, and a
        // degraded copy of the first one.
        let mut situations = vec![bare_situation(PaneStatus::Editor { dirty: true })];
        situations.extend(
            demo_situations()
                .into_iter()
                .filter(|situation| !situation.progress.is_empty()),
        );
        assert!(situations.len() > 1, "the demos include progress monitors");
        let mut degraded = situations[1].clone();
        for monitor in &mut degraded.progress {
            monitor.monitor_health = ilium_core::ProgressMonitorHealth::Degraded {
                consecutive_failures: 1,
                last_error: "probe timed out".to_owned(),
            };
        }
        situations.push(degraded);

        for (name, visual) in &visuals {
            let rules = StatusRules {
                version: defaults.version,
                defaults_version: defaults.defaults_version,
                rules: vec![Rule {
                    id: "always".to_owned(),
                    name: "Always".to_owned(),
                    enabled: true,
                    any_of: vec![AllOf {
                        all_of: vec![ConditionTerm {
                            condition: Condition::Always,
                            negated: false,
                        }],
                    }],
                    then: visual.clone(),
                }],
                fallback: None,
            };
            for situation in &situations {
                for motion in [MotionLevel::Full, MotionLevel::Reduced, MotionLevel::Off] {
                    // Two seconds in 125 ms steps covers every frame of an
                    // 8 frames per second preset and both pulse phases.
                    for elapsed_ms in (0..=2_000).step_by(125) {
                        let line = custom_pane_label(situation, &rules, elapsed_ms, motion);
                        let context = format!(
                            "{name} in {} at {elapsed_ms} ms, {motion:?}",
                            situation.name
                        );
                        assert_custom_title_offset(&line, &context);
                        let glyph = custom_slot_glyph(&line);
                        if matches!(visual.kind, VisualKind::Hidden) {
                            assert_eq!(glyph, "", "{context}");
                        } else {
                            assert!(
                                (1..=2).contains(&UnicodeWidthStr::width(glyph.as_str())),
                                "{context}: {glyph:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Renders one custom slot line into a one-row buffer and applies the same
    /// variation-selector pass the frame applies to the whole buffer.
    fn render_custom_slot_with_vs16_handling(line: &Line<'static>) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(ratatui::widgets::Paragraph::new(line.clone()), frame.area());
            })
            .unwrap();
        let mut buffer = terminal.backend().buffer().clone();
        crate::ui::skip_vs16_continuation_cells(&mut buffer, Rect::new(0, 0, 60, 1));
        buffer
    }

    #[test]
    fn custom_user_glyphs_with_variation_selectors_keep_titles_aligned() {
        use crate::config::MotionLevel;
        use ilium_core::status_rule_expression::{
            default_rules, demo_situations, AllOf, Condition, ConditionTerm, Rule, StatusRules,
            StatusVisual, VisualKind, VisualStyle,
        };

        // Every frame is a symbol followed by U+FE0F that measures two cells.
        // The slot must keep titles fixed and receive the VS16 cell handling.
        let selector_kinds = [
            VisualKind::Glyph("\u{26A0}\u{FE0F}".to_owned()),
            VisualKind::FrameAnimation {
                frames: vec![
                    "\u{23F8}\u{FE0F}".to_owned(),
                    "\u{1F5A5}\u{FE0F}".to_owned(),
                    "\u{269B}\u{FE0F}".to_owned(),
                ],
                frames_per_second: 4,
                ping_pong: true,
            },
            VisualKind::ProgressFrames {
                frames: vec![
                    "\u{23F8}\u{FE0F}".to_owned(),
                    "\u{1F5C2}\u{FE0F}".to_owned(),
                ],
            },
        ];
        let defaults = default_rules();
        let mut situations = vec![bare_situation(PaneStatus::Editor { dirty: true })];
        situations.extend(demo_situations());
        for kind in selector_kinds {
            let visual = StatusVisual {
                kind,
                style: VisualStyle {
                    bold: true,
                    ..VisualStyle::default()
                },
            };
            assert_eq!(
                crate::status_rule_visual::validate_visual(&visual, 2),
                Ok(()),
                "{:?}",
                visual.kind
            );
            let rules = StatusRules {
                version: defaults.version,
                defaults_version: defaults.defaults_version,
                rules: vec![Rule {
                    id: "always".to_owned(),
                    name: "Always".to_owned(),
                    enabled: true,
                    any_of: vec![AllOf {
                        all_of: vec![ConditionTerm {
                            condition: Condition::Always,
                            negated: false,
                        }],
                    }],
                    then: visual,
                }],
                fallback: None,
            };
            for situation in &situations {
                for motion in [MotionLevel::Full, MotionLevel::Off] {
                    for elapsed_ms in [0_u128, 250, 500, 750] {
                        let line = custom_pane_label(situation, &rules, elapsed_ms, motion);
                        let context = format!(
                            "{:?} in {} at {elapsed_ms} ms, {motion:?}",
                            rules.rules[0].then.kind, situation.name
                        );
                        assert_custom_title_offset(&line, &context);
                        let glyph = custom_slot_glyph(&line);
                        assert_eq!(UnicodeWidthStr::width(glyph.as_str()), 2, "{context}");
                        let slot_column = UnicodeWidthStr::width(line.spans[0].content.as_ref())
                            + UnicodeWidthStr::width(line.spans[1].content.as_ref());
                        let slot_column = u16::try_from(slot_column).unwrap();
                        let buffer = render_custom_slot_with_vs16_handling(&line);
                        assert_eq!(buffer[(slot_column, 0)].symbol(), glyph, "{context}");
                        assert_eq!(
                            buffer[(slot_column + 1, 0)].diff_option,
                            ratatui::buffer::CellDiffOption::Skip,
                            "{context}: the VS16 continuation cell is skipped"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn custom_animation_frames_advance_with_the_clock_and_freeze_when_motion_is_off() {
        use crate::config::MotionLevel;
        use ilium_core::status_rule_expression::default_rules;

        let rules = default_rules();
        let situation = bare_situation(PaneStatus::from_activity(
            AgentClass::Claude,
            AgentActivity::Working,
            Some(GoalState::Active),
        ));
        let glyph_at = |elapsed_ms: u128, motion: MotionLevel| {
            let line = custom_pane_label(&situation, &rules, elapsed_ms, motion);
            assert_custom_title_offset(&line, &format!("{elapsed_ms} ms {motion:?}"));
            custom_slot_glyph(&line)
        };
        let spinner = crate::status_rule_visual::BRAILLE_PRESETS[0].1;
        // The default "working toward a goal" rule spins at 8 frames per second.
        assert_eq!(glyph_at(0, MotionLevel::Full), spinner[0]);
        assert_eq!(glyph_at(125, MotionLevel::Full), spinner[1]);
        assert_eq!(glyph_at(1_000, MotionLevel::Full), spinner[8]);
        // Reduced motion caps the spinner at 2 frames per second.
        assert_eq!(glyph_at(125, MotionLevel::Reduced), spinner[0]);
        assert_eq!(glyph_at(500, MotionLevel::Reduced), spinner[1]);
        // Motion Off freezes on the first frame at any elapsed time.
        assert_eq!(glyph_at(0, MotionLevel::Off), spinner[0]);
        assert_eq!(glyph_at(125, MotionLevel::Off), spinner[0]);
        assert_eq!(glyph_at(123_456, MotionLevel::Off), spinner[0]);
    }

    #[test]
    fn custom_mode_hit_test_and_caution_use_the_single_slot_whatever_attention_would_show() {
        use crate::agent_monitoring::AgentMonitoringMode;
        use crate::status_icons::{StatusSlot, TooltipContent};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let area = Rect::new(0, 0, 40, 4);
        let tooltip = TooltipContent {
            title: "Custom rule".into(),
            body: "Shows the glyph !.".into(),
            reason: None,
        };
        let label: u16 = 2;
        // An Attention projection with both an objective and a now signal
        // would occupy two slots; Custom still renders one.
        let rows_with = |now: Option<TooltipContent>| PaintedTreeRows {
            list: area,
            area,
            toolbar: false,
            rows: vec![(
                TreeNodeHit {
                    id: ROOT_ID,
                    row: 1,
                    line: 0,
                },
                label,
            )],
            monitoring_mode: AgentMonitoringMode::Custom,
            layout_slots: None,
            blocking_error_display: Default::default(),
            values: vec![PaintedRowValues {
                node_id: ROOT_ID,
                status: [None, Some(tooltip.clone()), now],
                worktree: None,
                cost_title: String::new(),
                cost_card: None,
            }],
            cost_option: Default::default(),
            selected_node: None,
            action: None,
            _metadata: None,
        };
        let mut rows = rows_with(Some(tooltip.clone()));
        let slot_start = label + OBJECTIVE_SLOT_OFFSET;
        let slot_end = slot_start + crate::status_icons::OBJECTIVE_COLUMN_WIDTH as u16;
        for x in label..slot_start {
            assert_eq!(
                rows.status_at(Position::new(x, 1)),
                Some((ROOT_ID, StatusSlot::Identity, Position::new(label, 1))),
                "x={x}"
            );
        }
        for x in slot_start..slot_end {
            assert_eq!(
                rows.status_at(Position::new(x, 1)),
                Some((ROOT_ID, StatusSlot::Now, Position::new(slot_start, 1))),
                "x={x}"
            );
        }
        // The title starts right after the slot: never a status hit, even
        // though an Attention row with two signals would extend further.
        assert_eq!(rows.status_at(Position::new(slot_end, 1)), None);
        assert_eq!(rows.status_at(Position::new(slot_end + 1, 1)), None);
        assert_eq!(
            rows.status_tooltip(ROOT_ID, StatusSlot::Now),
            Some(&tooltip)
        );

        let mut terminal = Terminal::new(TestBackend::new(40, 4)).unwrap();
        let frame = terminal
            .draw(|frame| {
                rows.paint_blocking_errors(frame, &HashSet::from([ROOT_ID]));
            })
            .unwrap();
        assert_eq!(frame.buffer[(slot_start, 1)].symbol(), "⚠");
        assert_eq!(frame.buffer[(slot_end, 1)].symbol(), " ");

        // Without a slot tooltip (a non-pane row) the slot owns no hover.
        let rows = rows_with(None);
        assert_eq!(rows.status_at(Position::new(slot_start, 1)), None);
    }

    #[test]
    fn node_label_aligns_text_after_narrow_and_wide_icons() {
        let labels = [
            node_label(Span::raw(">"), None, Span::raw("shell")),
            node_label(Span::raw("\u{1F4C1}"), None, Span::raw("group")),
            node_label(
                Span::raw(AGENT_ICON),
                Some(Span::raw("\u{25cf}")),
                Span::raw("Codex: agent"),
            ),
        ];

        for label in labels {
            let icon_width = label.spans[..3]
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>();
            assert_eq!(icon_width, usize::from(NOW_SLOT_OFFSET) + 2);
        }
    }

    #[test]
    fn every_documented_icon_pair_keeps_titles_aligned_with_normal_and_stable_glyphs() {
        let signal_pairs: Vec<(u8, u8)> =
            include_str!("../../ilium-core/tests/fixtures/pane_icon_pairs.tsv")
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| {
                    let mut fields = line.split('\t');
                    let _category = fields.next()?;
                    let _row = fields.next()?;
                    let _activity_rule = fields.next()?;
                    let _objective_rule = fields.next()?;
                    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
                })
                .collect();
        assert_eq!(signal_pairs.len(), 126);

        let now_signal = |number| match number {
            1 => ilium_core::NowSignal::NeedsApproval,
            2 => ilium_core::NowSignal::Working,
            3 => ilium_core::NowSignal::WaitingSubagents,
            4 => ilium_core::NowSignal::Settling,
            5 => ilium_core::NowSignal::Parked,
            6 => ilium_core::NowSignal::FinishedUnread,
            7 => ilium_core::NowSignal::Idle,
            8 => ilium_core::NowSignal::ShellOutput(ilium_core::ShellOutputPhase::Fast),
            9 => ilium_core::NowSignal::None,
            _ => panic!("unknown D5 now-signal id {number}"),
        };
        let objective_signal = |number| match number {
            0 => ilium_core::ObjectiveSignal::None,
            1 => ilium_core::ObjectiveSignal::Goal(ilium_core::GoalState::Active),
            2 => ilium_core::ObjectiveSignal::Goal(ilium_core::GoalState::Paused),
            3 => ilium_core::ObjectiveSignal::Goal(ilium_core::GoalState::Blocked),
            4 => ilium_core::ObjectiveSignal::Goal(ilium_core::GoalState::UsageLimited),
            5 => ilium_core::ObjectiveSignal::Goal(ilium_core::GoalState::Reached),
            6 => ilium_core::ObjectiveSignal::Task(ilium_core::TaskSignal::Pending),
            7 => ilium_core::ObjectiveSignal::Task(ilium_core::TaskSignal::Running {
                bucket: 6,
                degraded: false,
            }),
            8 => ilium_core::ObjectiveSignal::Task(ilium_core::TaskSignal::Done { unread: true }),
            9 => ilium_core::ObjectiveSignal::Task(ilium_core::TaskSignal::Error { unread: true }),
            10 => ilium_core::ObjectiveSignal::Task(ilium_core::TaskSignal::MonitorFailed {
                unread: true,
            }),
            11 => ilium_core::ObjectiveSignal::ScheduledInput,
            _ => panic!("unknown D5 objective-signal id {number}"),
        };

        let icons = IconSettings::default();
        let agent_identifiers = AgentIdentifierSettings::default();
        for use_stable_glyphs in [false, true] {
            let mut rows = signal_pairs
                .iter()
                .enumerate()
                .map(|(index, (now, objective))| {
                    status_row_label(
                        Span::raw(
                            icons
                                .glyph_for_display(IconTarget::Codex, use_stable_glyphs)
                                .to_string(),
                        ),
                        crate::status_icons::objective_span(
                            objective_signal(*objective),
                            &icons,
                            use_stable_glyphs,
                        ),
                        crate::status_icons::now_span(
                            now_signal(*now),
                            &icons,
                            0,
                            use_stable_glyphs,
                        ),
                        Span::raw(format!("Title-{index:03}")),
                    )
                })
                .collect::<Vec<_>>();
            rows.push(node_label(
                Span::raw(
                    icons
                        .glyph_for_display(IconTarget::Project, use_stable_glyphs)
                        .to_string(),
                ),
                None,
                Span::raw("Title-project"),
            ));
            rows.push(node_label(
                Span::raw(
                    icons
                        .glyph_for_display(IconTarget::Folder, use_stable_glyphs)
                        .to_string(),
                ),
                None,
                Span::raw("Title-folder"),
            ));
            rows.push(pane_label_with_icons(
                &PaneStatus::Editor { dirty: false },
                "Title-editor",
                PaneLabelContext {
                    elapsed_ms: 0,
                    is_title_loading: false,
                    terminal_activity_phase: None,
                    agent_identifiers: &agent_identifiers,
                    agent_model: None,
                    icons: &icons,
                    editor_filename: None,
                    progress: &[],
                    has_scheduled_input: false,
                    use_stable_glyphs,
                    agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                    attention_progress_reports: true,
                    custom_status_rules: None,
                    supplementary: Default::default(),
                    screen_observations: None,
                    screen_pane_id: None,
                    icon_motion: crate::config::MotionLevel::Full,
                    activity_stale: None,
                    attention_running_indicator:
                        crate::agent_monitoring::AttentionRunningIndicator::default(),
                },
            ));

            let row_count = rows.len();
            let mut terminal = Terminal::new(TestBackend::new(96, row_count as u16)).unwrap();
            terminal
                .draw(|frame| {
                    frame.render_widget(ratatui::widgets::Paragraph::new(rows), frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let title_columns = (0..row_count)
                .map(|row| {
                    (0..96)
                        .find(|column| buffer[(*column, row as u16)].symbol() == "T")
                        .expect("each matrix row renders a title")
                })
                .collect::<Vec<_>>();
            assert!(
                title_columns.iter().all(|column| *column == 8),
                "title offsets differ with stable glyphs {use_stable_glyphs}: {title_columns:?}"
            );
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn render_tree_buffer(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        transitions: &TreeTransitions,
        recently_created: &HashMap<NodeId, u128>,
        elapsed_ms: u128,
    ) -> Buffer {
        render_tree_buffer_in_area(
            tree,
            state,
            transitions,
            recently_created,
            elapsed_ms,
            Rect::new(0, 0, 40, 8),
            false,
        )
    }

    fn render_tree_buffer_in_area(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        transitions: &TreeTransitions,
        recently_created: &HashMap<NodeId, u128>,
        elapsed_ms: u128,
        area: Rect,
        show_project_separators: bool,
    ) -> Buffer {
        render_tree_buffer_with_branch_visibility(
            tree,
            state,
            transitions,
            recently_created,
            elapsed_ms,
            area,
            (true, &HashMap::new(), show_project_separators),
        )
    }

    fn render_tree_buffer_with_branch_visibility(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        transitions: &TreeTransitions,
        recently_created: &HashMap<NodeId, u128>,
        elapsed_ms: u128,
        area: Rect,
        branch_rendering: (bool, &HashMap<NodeId, WorkspaceGitStatus>, bool),
    ) -> Buffer {
        render_tree_buffer_with_models(
            tree,
            state,
            transitions,
            recently_created,
            elapsed_ms,
            area,
            branch_rendering,
            &HashMap::new(),
            None,
        )
    }

    #[derive(Clone, Copy)]
    struct DetectionRenderInput<'a> {
        evidence: &'a HashMap<NodeId, ilium_ipc::PaneDetectionEvidence>,
        now: u64,
        mode: crate::agent_monitoring::AgentMonitoringMode,
    }

    #[allow(clippy::too_many_arguments)] // Test renderer takes every tree model input explicitly.
    fn render_tree_buffer_with_models(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        transitions: &TreeTransitions,
        recently_created: &HashMap<NodeId, u128>,
        elapsed_ms: u128,
        area: Rect,
        branch_rendering: (bool, &HashMap<NodeId, WorkspaceGitStatus>, bool),
        agent_models: &HashMap<NodeId, String>,
        detection: Option<DetectionRenderInput<'_>>,
    ) -> Buffer {
        render_tree_layout_for_test(
            tree,
            state,
            transitions,
            recently_created,
            elapsed_ms,
            area,
            branch_rendering,
            agent_models,
            &TreeRowLayout::default(),
            detection,
        )
        .0
    }

    #[allow(clippy::too_many_arguments)] // Matches the existing test renderer and adds the layout under test.
    fn render_tree_layout_for_test(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        transitions: &TreeTransitions,
        recently_created: &HashMap<NodeId, u128>,
        elapsed_ms: u128,
        area: Rect,
        branch_rendering: (bool, &HashMap<NodeId, WorkspaceGitStatus>, bool),
        agent_models: &HashMap<NodeId, String>,
        row_layout: &TreeRowLayout,
        detection: Option<DetectionRenderInput<'_>>,
    ) -> (Buffer, PaintedTreeRows) {
        let (show_branch_line, workspace_git_statuses, show_project_separators) = branch_rendering;
        let titles_loading = HashSet::new();
        let agent_identifiers = AgentIdentifierSettings::default();
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut painted = None;
        terminal
            .draw(|frame| {
                painted = Some(render(
                    frame,
                    area,
                    tree,
                    state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: false,
                        elapsed_ms,
                        terminal_activity_elapsed_ms: elapsed_ms,
                        current_unix_millis: detection.map_or(0, |input| input.now),
                        detection_evidence: detection.map(|input| input.evidence),
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &titles_loading,
                        recently_created,
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: None,
                        transitions,
                        agent_identifiers: &agent_identifiers,
                        agent_models,
                        icons: &IconSettings::default(),
                        row_layout,
                        workspace_git_statuses,
                        show_worktree_branch_line: show_branch_line,
                        tree_order: TreeOrder::Manual,
                        show_project_separators,
                        sidebar_density: SidebarDensity::default(),
                        use_stable_glyphs: false,
                        agent_monitoring_mode: detection.map_or(
                            crate::agent_monitoring::AgentMonitoringMode::Normal,
                            |input| input.mode,
                        ),
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &HashSet::new(),
                        blocking_errors: None,
                        pane_view: None,
                        cost: None,
                        hover: TreeHoverState::default(),
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                ));
            })
            .unwrap();
        (terminal.backend().buffer().clone(), painted.unwrap())
    }

    #[test]
    fn tree_row_layout_right_icons_and_hit_targets_share_geometry() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "Layout test").unwrap();
        let pane = tree
            .add_pane(
                group,
                "a very long pane title that must truncate before icons",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        for width in [16, 40, 80] {
            for mut layout in [TreeRowLayout::all_right(), TreeRowLayout::mixed()] {
                for hide in [false, true] {
                    if hide {
                        layout.hidden.push(TreeRowElement::Activity);
                    }
                    let mut state = TreeState::default();
                    state.open(vec![group]);
                    let (buffer, painted) = render_tree_layout_for_test(
                        &tree,
                        &mut state,
                        &TreeTransitions::default(),
                        &HashMap::new(),
                        10000,
                        Rect::new(0, 0, width, 16),
                        (false, &HashMap::new(), false),
                        &HashMap::new(),
                        &layout,
                        None,
                    );
                    let (hit, label) = painted.rows.iter().find(|(hit, _)| hit.id == pane).unwrap();
                    let slots = &painted.layout_slots.as_ref().unwrap()[&pane];
                    for &(element, start, size) in slots {
                        if size == 0 {
                            continue;
                        }
                        let x = label + start as u16;
                        assert!(x + size as u16 <= painted.list.right());
                        let target = painted.status_at(Position::new(x, hit.row));
                        if element == TreeRowElement::Title {
                            assert!(target.is_none());
                        } else {
                            let expected = match element {
                                TreeRowElement::Identity => {
                                    crate::status_icons::StatusSlot::Identity
                                }
                                TreeRowElement::Objective => {
                                    crate::status_icons::StatusSlot::Objective
                                }
                                TreeRowElement::Activity => crate::status_icons::StatusSlot::Now,
                                TreeRowElement::Title => unreachable!(),
                            };
                            assert_eq!(target, Some((pane, expected, Position::new(x, hit.row))));
                        }
                        if element == TreeRowElement::Identity {
                            assert_ne!(buffer[(x, hit.row)].symbol(), " ");
                        }
                    }
                    if hide {
                        assert!(slots
                            .iter()
                            .all(|(element, _, _)| *element != TreeRowElement::Activity));
                    }
                }
            }
        }
    }

    fn buffer_row_text(buffer: &Buffer, row: u16) -> String {
        (buffer.area.x..buffer.area.right())
            .map(|column| buffer[(column, row)].symbol())
            .collect()
    }

    #[test]
    fn detection_freshness_renders_expiry_recovery_unknown_and_retains_goal_and_unread() {
        use crate::agent_monitoring::AgentMonitoringMode;
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane = tree
            .add_pane(
                group,
                "freshness probe",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        let working = PaneStatus::from_activity(
            AgentClass::Codex,
            AgentActivity::Working,
            Some(GoalState::Active),
        );
        tree.set_pane_status(pane, working.clone()).unwrap();
        let observed = 1_700_000_000_000;
        let mut evidence = HashMap::from([(
            pane,
            ilium_ipc::PaneDetectionEvidence {
                applied_status: working.clone(),
                observed_at_unix_millis: observed,
                stale_after_millis: 30_000,
                identity: None,
                activity: None,
                goal: None,
            },
        )]);
        let render_row = |tree: &Tree,
                          evidence: &HashMap<NodeId, ilium_ipc::PaneDetectionEvidence>,
                          now,
                          mode| {
            let mut state = TreeState::default();
            state.open(vec![group]);
            let buffer = render_tree_buffer_with_models(
                tree,
                &mut state,
                &TreeTransitions::default(),
                &HashMap::new(),
                0,
                Rect::new(0, 0, 80, 10),
                (false, &HashMap::new(), false),
                &HashMap::new(),
                Some(DetectionRenderInput {
                    evidence,
                    now,
                    mode,
                }),
            );
            (0..buffer.area.height)
                .map(|row| buffer_row_text(&buffer, row))
                .find(|row| row.contains("freshness probe"))
                .unwrap()
        };
        for mode in [AgentMonitoringMode::Normal, AgentMonitoringMode::Attention] {
            let fresh = render_row(&tree, &evidence, observed + 29_999, mode);
            assert!(!fresh.contains('⚠'), "{fresh}");
            assert_eq!(
                fresh.contains("🎯"),
                mode == AgentMonitoringMode::Normal,
                "Attention's working priority intentionally hides the goal slot: {fresh}"
            );
            let stale = render_row(&tree, &evidence, observed + 30_000, mode);
            assert!(stale.contains('⚠'), "{stale}");
            assert_eq!(
                stale.contains("🎯"),
                mode == AgentMonitoringMode::Normal,
                "Freshness must preserve the selected monitoring projection: {stale}"
            );
            assert!(
                matches!(&tree.get(pane).unwrap().kind, NodeKind::Pane { status, .. } if status == &working)
            );
            assert!(!stale.chars().any(|glyph| SPINNER_FRAMES.contains(&glyph)));
            assert!(crate::status_icons::detection_freshness_expired_since(
                &evidence,
                observed + 29_999,
                observed + 30_000
            ));
        }
        evidence.get_mut(&pane).unwrap().observed_at_unix_millis = observed + 30_000;
        assert!(!render_row(
            &tree,
            &evidence,
            observed + 30_001,
            AgentMonitoringMode::Normal
        )
        .contains('⚠'));
        assert!(render_row(
            &tree,
            &HashMap::new(),
            observed,
            AgentMonitoringMode::Normal
        )
        .contains('⚠'));
        let done = PaneStatus::from_activity(
            AgentClass::Codex,
            AgentActivity::Done,
            Some(GoalState::Active),
        );
        tree.set_pane_status(pane, done.clone()).unwrap();
        let unread = render_row(&tree, &evidence, observed, AgentMonitoringMode::Normal);
        assert!(
            unread.contains('⚠') && unread.contains("[done]") && unread.contains("🎯"),
            "{unread}"
        );
        assert!(
            matches!(&tree.get(pane).unwrap().kind, NodeKind::Pane { status, .. } if status == &done)
        );
    }

    #[test]
    fn row_translation_moves_the_complete_buffer_run_left_and_dims_it() {
        let area = Rect::new(0, 0, 12, 2);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new("ABCDEFGHIJ"), area);
                let mut cells = Vec::new();
                translate_row_left(
                    frame,
                    Rect::new(0, 0, 10, 1),
                    0,
                    TreeRowMotion {
                        left_offset: 3,
                        is_dimmed: true,
                    },
                    &mut cells,
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(&buffer_row_text(buffer, 0)[..7], "DEFGHIJ");
        assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(buffer[(7, 0)].symbol(), " ");
    }

    #[test]
    fn added_row_slides_into_place_before_the_creation_blink() {
        let mut previous_tree = Tree::new();
        let group_id = previous_tree.add_group(ROOT_ID, "work").unwrap();
        let mut new_tree = previous_tree.clone();
        let pane_id = new_tree
            .add_pane(
                group_id,
                "newly-created-pane",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        let mut transitions = TreeTransitions::default();
        let pulse_starts = transitions.observe_snapshot_change(&previous_tree, &new_tree, 0);
        let recently_created = pulse_starts.into_iter().collect::<HashMap<_, _>>();
        let mut state = TreeState::default();
        state.open(vec![group_id]);
        let pane_row = list_area(Rect::new(0, 0, 40, 8)).y + 1;

        let entering =
            render_tree_buffer(&new_tree, &mut state, &transitions, &recently_created, 0);
        assert!(!buffer_row_text(&entering, pane_row).contains("newly-created-pane"));
        assert!((entering.area.x..entering.area.right()).any(|column| {
            entering[(column, pane_row)]
                .modifier
                .contains(Modifier::DIM)
        }));

        let settled = render_tree_buffer(
            &new_tree,
            &mut state,
            &transitions,
            &recently_created,
            crate::tree_transitions::TREE_ENTRY_TRANSITION_MS,
        );
        assert!(buffer_row_text(&settled, pane_row).contains("newly-created-pane"));
        assert!((settled.area.x..settled.area.right()).any(|column| {
            settled[(column, pane_row)]
                .modifier
                .contains(Modifier::REVERSED)
        }));
        assert!(should_flash(
            pane_id,
            &recently_created,
            crate::tree_transitions::TREE_ENTRY_TRANSITION_MS
        ));
    }

    #[test]
    fn entering_worktree_moves_and_dims_both_lines_together() {
        let mut previous_tree = Tree::new();
        let group = previous_tree
            .add_project(PathBuf::from("/tmp/repo"))
            .unwrap();
        let mut new_tree = previous_tree.clone();
        let pane = new_tree
            .add_pane(group, "agent", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        new_tree
            .set_pane_workspace(
                pane,
                Some(ilium_core::PaneWorkspace {
                    workspace_id: Some("test".into()),
                    repo_common_dir: PathBuf::from("/tmp/repo/.git"),
                    worktree_root: PathBuf::from("/tmp/worktree"),
                    branch: "agent/fix".into(),
                    base_ref: "main".into(),
                    base_commit: "abcdef0".into(),
                    created_by_ilium: true,
                    created_at_unix: 0,
                }),
            )
            .unwrap();
        let mut transitions = TreeTransitions::default();
        transitions.observe_snapshot_change(&previous_tree, &new_tree, 0);
        let mut state = TreeState::default();
        state.open(vec![group]);
        let first_row = list_area(Rect::new(0, 0, 40, 8)).y + 1;

        let entering = render_tree_buffer(&new_tree, &mut state, &transitions, &HashMap::new(), 0);
        for row in first_row..=first_row + 1 {
            assert!((entering.area.x..entering.area.right())
                .any(|column| entering[(column, row)].modifier.contains(Modifier::DIM)));
        }
        let settled = render_tree_buffer(
            &new_tree,
            &mut state,
            &transitions,
            &HashMap::new(),
            crate::tree_transitions::TREE_ENTRY_TRANSITION_MS,
        );
        assert!(buffer_row_text(&settled, first_row).contains("agent"));
        let branch_row = buffer_row_text(&settled, first_row + 1);
        assert!(
            branch_row.contains("agent/fix"),
            "branch row: {branch_row:?}"
        );
        assert!(branch_row.contains("🌿"), "branch row: {branch_row:?}");
    }

    #[test]
    fn removed_row_slides_left_then_disappears_from_the_presentation_tree() {
        let mut previous_tree = Tree::new();
        let group_id = previous_tree.add_group(ROOT_ID, "work").unwrap();
        let pane_id = previous_tree
            .add_pane(
                group_id,
                "departing-pane",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        let mut new_tree = previous_tree.clone();
        new_tree.remove_node(pane_id).unwrap();
        let mut transitions = TreeTransitions::default();
        transitions.observe_snapshot_change(&previous_tree, &new_tree, 0);
        let mut state = TreeState::default();
        state.open(vec![group_id]);
        let pane_row = list_area(Rect::new(0, 0, 40, 8)).y + 1;

        let first = render_tree_buffer(&new_tree, &mut state, &transitions, &HashMap::new(), 0);
        assert!(buffer_row_text(&first, pane_row).contains("departing-pane"));

        let almost_gone = render_tree_buffer(
            &new_tree,
            &mut state,
            &transitions,
            &HashMap::new(),
            crate::tree_transitions::TREE_ENTRY_TRANSITION_MS - 1,
        );
        assert!(!buffer_row_text(&almost_gone, pane_row).contains("departing-pane"));
        assert!((almost_gone.area.x..almost_gone.area.right())
            .any(|column| almost_gone[(column, pane_row)]
                .modifier
                .contains(Modifier::DIM)));

        let gone = render_tree_buffer(
            &new_tree,
            &mut state,
            &transitions,
            &HashMap::new(),
            crate::tree_transitions::TREE_ENTRY_TRANSITION_MS,
        );
        assert!(!buffer_row_text(&gone, pane_row).contains("departing-pane"));
        assert_eq!(transitions.presentation_tree(220), None);
    }

    #[test]
    fn selected_row_highlight_tracks_the_presentation_tree_during_a_removal_transition() {
        // Regression test for a stale-data bug: `paint_selected_row` used to
        // be called with the *authoritative* (new-tree) flattened items/state
        // even on frames where the buffer actually holds the *presentation*
        // (previous-tree) rows -- see `render`'s doc comments. When a node
        // above the selection is mid-removal, the two trees disagree on the
        // selected node's row, so the bug painted the highlight over the
        // wrong (departing) row in addition to the widget's own correct one.
        let mut previous_tree = Tree::new();
        let group_id = previous_tree.add_group(ROOT_ID, "work").unwrap();
        let pane_a = previous_tree
            .add_pane(group_id, "pane-a", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let pane_b = previous_tree
            .add_pane(group_id, "pane-b", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let mut new_tree = previous_tree.clone();
        new_tree.remove_node(pane_a).unwrap();
        let mut transitions = TreeTransitions::default();
        transitions.observe_snapshot_change(&previous_tree, &new_tree, 0);

        let mut state = TreeState::default();
        state.open(vec![group_id]);
        state.select(vec![group_id, pane_b]);

        let buffer = render_tree_buffer(&new_tree, &mut state, &transitions, &HashMap::new(), 0);
        let list = list_area(Rect::new(0, 0, 40, 8));

        let pane_b_row = (list.y..list.bottom())
            .find(|&row| buffer_row_text(&buffer, row).contains("pane-b"))
            .expect("pane-b is still visible during the removal transition");
        let highlighted_rows: Vec<u16> = (list.y..list.bottom())
            .filter(|&row| {
                (list.x..list.right()).any(|column| buffer[(column, row)].bg == theme::accent_bg())
            })
            .collect();

        assert_eq!(
            highlighted_rows,
            vec![pane_b_row],
            "exactly the row actually showing the selected node's text should be highlighted"
        );
    }

    #[test]
    fn agent_identifier_modes_render_full_names_letters_icons_or_nothing() {
        let status = PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None);
        let mut settings = AgentIdentifierSettings {
            mode: AgentIdentifierMode::FullName,
            ..AgentIdentifierSettings::default()
        };

        let full_name = pane_label(&status, "Fix auth", 0, false, &settings, None);
        assert_eq!(full_name.spans[0].content.trim(), "");
        assert!(line_text(&full_name).ends_with("Claude: Fix auth"));

        settings.mode = AgentIdentifierMode::Letter;
        let letter = pane_label(&status, "Fix auth", 0, false, &settings, None);
        assert_eq!(letter.spans[0].content.trim(), "");
        assert!(line_text(&letter).ends_with("C: Fix auth"));

        settings.mode = AgentIdentifierMode::Icon;
        settings.claude_icon = crate::config::ClaudeAgentIcon::Lobster;
        let icon = pane_label(&status, "Fix auth", 0, false, &settings, None);
        assert_eq!(icon.spans[0].content.trim_end(), "🦞");
        assert!(line_text(&icon).ends_with("Fix auth"));
        assert!(!line_text(&icon).contains("Claude:"));

        settings.mode = AgentIdentifierMode::Hidden;
        let hidden = pane_label(&status, "Fix auth", 0, false, &settings, None);
        assert_eq!(hidden.spans[0].content.trim(), "");
        assert!(line_text(&hidden).ends_with("Fix auth"));
        assert!(!line_text(&hidden).contains("Claude:"));
    }

    #[test]
    fn rendered_tree_rows_show_mixed_provider_models_for_more_than_sixteen_sessions() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "mixed model rows").unwrap();
        let cases = [
            (AgentClass::Codex, "gpt-6.1-sol"),
            (AgentClass::Claude, "claude-opus-4-1"),
            (AgentClass::Antigravity, "Gemini 3.8 Flash (High)"),
        ];
        let mut models = HashMap::new();
        let mut rows = Vec::new();
        for index in 0..21 {
            let (class, model) = &cases[index % cases.len()];
            let title = format!("model-session-{index:02}");
            let pane = tree
                .add_pane(group, &title, ilium_core::PaneContentKind::Terminal)
                .unwrap();
            tree.set_pane_status(
                pane,
                PaneStatus::from_activity(class.clone(), AgentActivity::Idle, None),
            )
            .unwrap();
            models.insert(pane, (*model).to_string());
            let glyph = crate::agent_toolbar::model_icon_glyph(
                class.clone(),
                model,
                &IconSettings::default(),
            )
            .expect("each representative provider model has a toolbar glyph")
            .to_string();
            rows.push((title, glyph));
        }

        let mut state = TreeState::default();
        state.open(vec![group]);
        let buffer = render_tree_buffer_with_models(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            Rect::new(0, 0, 64, 28),
            (true, &HashMap::new(), false),
            &models,
            None,
        );

        for (title, glyph) in rows {
            let row = (buffer.area.y..buffer.area.bottom())
                .find(|&row| buffer_row_text(&buffer, row).contains(&title))
                .unwrap_or_else(|| panic!("rendered tree is missing pane {title}"));
            assert!(
                buffer_row_text(&buffer, row).contains(&glyph),
                "rendered row for {title} must show its toolbar model glyph {glyph}"
            );
        }
    }

    #[test]
    fn rendered_tree_rows_match_supported_model_glyphs_and_provider_fallbacks() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "toolbar model mappings").unwrap();
        let icons = IconSettings::default();
        let identifiers = AgentIdentifierSettings::default();
        let cases = [
            (AgentClass::Claude, "claude-haiku-4-5", true),
            (AgentClass::Claude, "claude-sonnet-5", true),
            (AgentClass::Claude, "claude-opus-4-1", true),
            (AgentClass::Claude, "claude-fable-1", true),
            (AgentClass::Codex, "gpt-6.1-sol", true),
            (AgentClass::Codex, "gpt-6-astra", true),
            (AgentClass::Codex, "gpt-6-luna", true),
            (AgentClass::Antigravity, "gemini-3-pro", true),
            (AgentClass::Antigravity, "Gemini 3.8 Flash (High)", true),
            (AgentClass::Claude, "claude-unmapped-model", false),
            (AgentClass::Codex, "gpt-5.6-terra", false),
            (AgentClass::Antigravity, "Gemini 3.8 Ultra", false),
        ];
        let mut models = HashMap::new();
        let mut expected_rows = Vec::new();
        for (index, (class, model, has_model_glyph)) in cases.iter().enumerate() {
            let pane_name = format!("mapped-model-{index:02}");
            let pane = tree
                .add_pane(group, &pane_name, ilium_core::PaneContentKind::Terminal)
                .unwrap();
            tree.set_pane_status(
                pane,
                PaneStatus::from_activity(class.clone(), AgentActivity::Idle, None),
            )
            .unwrap();
            models.insert(pane, (*model).to_string());
            let model_glyph = crate::agent_toolbar::model_icon_glyph(class.clone(), model, &icons);
            let expected_glyph = if *has_model_glyph {
                model_glyph.expect("supported model family has a toolbar glyph")
            } else {
                assert!(
                    model_glyph.is_none(),
                    "unknown model must use provider fallback"
                );
                agent_node_icon(class, &identifiers, &icons)
            };
            expected_rows.push((pane_name, expected_glyph.to_string()));
        }

        let mut state = TreeState::default();
        state.open(vec![group]);
        let buffer = render_tree_buffer_with_models(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            Rect::new(0, 0, 64, 24),
            (true, &HashMap::new(), false),
            &models,
            None,
        );

        for (title, expected_glyph) in expected_rows {
            let row = (buffer.area.y..buffer.area.bottom())
                .find(|&row| buffer_row_text(&buffer, row).contains(&title))
                .unwrap_or_else(|| panic!("rendered tree is missing pane {title}"));
            assert!(
                buffer_row_text(&buffer, row).contains(&expected_glyph),
                "rendered row for {title} must display {expected_glyph}"
            );
        }
    }

    #[test]
    fn recorded_model_icon_overrides_provider_icon_only_for_icon_identifiers() {
        let status = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Idle, None);
        let icons = IconSettings::default();
        let label = |mode, model| {
            let identifiers = AgentIdentifierSettings {
                mode,
                ..AgentIdentifierSettings::default()
            };
            pane_label_with_icons(
                &status,
                "Review",
                PaneLabelContext {
                    elapsed_ms: 0,
                    is_title_loading: false,
                    terminal_activity_phase: None,
                    agent_identifiers: &identifiers,
                    agent_model: model,
                    icons: &icons,
                    editor_filename: None,
                    progress: &[],
                    has_scheduled_input: false,
                    use_stable_glyphs: false,
                    agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                    attention_progress_reports: true,
                    custom_status_rules: None,
                    supplementary: Default::default(),
                    screen_observations: None,
                    screen_pane_id: None,
                    icon_motion: crate::config::MotionLevel::Full,
                    activity_stale: None,
                    attention_running_indicator:
                        crate::agent_monitoring::AttentionRunningIndicator::default(),
                },
            )
        };

        let model_icon = label(AgentIdentifierMode::Icon, Some("gpt-6-astra"));
        assert_eq!(model_icon.spans[0].content.trim_end(), "⭐");

        let provider_fallback = label(AgentIdentifierMode::Icon, Some("gpt-5.6-terra"));
        assert_eq!(
            provider_fallback.spans[0].content.trim_end(),
            AgentIdentifierSettings::default().codex_icon.glyph()
        );

        let letter = label(AgentIdentifierMode::Letter, Some("gpt-6-astra"));
        assert!(line_text(&letter).ends_with("X: Review"));

        let unavailable = PaneStatus::AgentUnavailable(Box::new(ilium_core::AgentRecovery {
            last_known_state: ilium_core::AgentState::from_activity(
                AgentClass::Codex,
                AgentActivity::Idle,
                None,
            ),
            process: ilium_core::AgentProcessKey {
                class: AgentClass::Codex,
                process_id: 42,
                started_at_unix_seconds: 1,
            },
            availability: ilium_core::AgentAvailability::Exited(
                ilium_core::AgentExitOutcome::ExitCode(0),
            ),
            signal_name: None,
            session_id: Some("retained-session".into()),
            last_prompt: None,
            previous_exact_prompt: None,
            latest_prompt_unavailable: false,
        }));
        let unavailable_label = pane_label_with_icons(
            &unavailable,
            "Review",
            PaneLabelContext {
                elapsed_ms: 0,
                is_title_loading: false,
                terminal_activity_phase: None,
                agent_identifiers: &AgentIdentifierSettings {
                    mode: AgentIdentifierMode::Icon,
                    ..AgentIdentifierSettings::default()
                },
                agent_model: Some("gpt-6-astra"),
                icons: &icons,
                editor_filename: None,
                progress: &[],
                has_scheduled_input: false,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                supplementary: Default::default(),
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                activity_stale: None,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
            },
        );
        assert_eq!(unavailable_label.spans[0].content.trim_end(), "⭐");
        assert_eq!(
            unavailable_label.spans[0].style.fg,
            Some(Color::DarkGray),
            "unavailable model icons keep the dim recovery styling"
        );

        let unavailable_fallback = pane_label_with_icons(
            &unavailable,
            "Review",
            PaneLabelContext {
                elapsed_ms: 0,
                is_title_loading: false,
                terminal_activity_phase: None,
                agent_identifiers: &AgentIdentifierSettings {
                    mode: AgentIdentifierMode::Icon,
                    ..AgentIdentifierSettings::default()
                },
                agent_model: Some("gpt-5.6-terra"),
                icons: &icons,
                editor_filename: None,
                progress: &[],
                has_scheduled_input: false,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                supplementary: Default::default(),
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                activity_stale: None,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
            },
        );
        assert_eq!(
            unavailable_fallback.spans[0].content.trim_end(),
            AgentIdentifierSettings::default().codex_icon.glyph(),
            "unknown retained models keep the provider icon"
        );
        assert_eq!(
            unavailable_fallback.spans[0].style.fg,
            Some(Color::DarkGray),
            "provider fallback keeps the unavailable recovery styling"
        );
    }

    #[test]
    fn codex_letter_is_x_and_every_curated_icon_fits_the_fixed_column() {
        let status = PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None);
        let mut settings = AgentIdentifierSettings {
            mode: AgentIdentifierMode::Letter,
            ..AgentIdentifierSettings::default()
        };
        let letter = pane_label(&status, "Review", 0, false, &settings, None);
        assert!(line_text(&letter).ends_with("X: Review"));

        settings.mode = AgentIdentifierMode::Icon;
        for icon in crate::config::CodexAgentIcon::ALL {
            settings.codex_icon = icon;
            let line = pane_label(&status, "Review", 0, false, &settings, None);
            assert_eq!(line.spans[0].content.trim_end(), icon.glyph());
            assert_eq!(
                UnicodeWidthStr::width(line.spans[0].content.as_ref()),
                NODE_ICON_COLUMN_WIDTH
            );
        }
        for icon in crate::config::ClaudeAgentIcon::ALL {
            assert!(UnicodeWidthStr::width(icon.glyph()) <= NODE_ICON_COLUMN_WIDTH);
        }
    }

    #[test]
    fn variation_selector_and_ambiguous_width_icons_preserve_fixed_columns() {
        for icon in ["⏸️", "🖥️", "⚛️", "🗂️"] {
            assert_eq!(UnicodeWidthStr::width(icon), 2, "{icon:?}");
        }
        for icon in ["⌂", "·", "◷", "@", "||", "ok"] {
            let column = fixed_width_icon_column(icon, NODE_ICON_COLUMN_WIDTH);
            assert_eq!(
                UnicodeWidthStr::width(column.as_str()),
                NODE_ICON_COLUMN_WIDTH,
                "{icon:?}"
            );
        }
    }

    #[test]
    fn hidden_agent_identifier_preserves_every_activity_indicator() {
        let settings = AgentIdentifierSettings {
            mode: AgentIdentifierMode::Hidden,
            ..AgentIdentifierSettings::default()
        };
        for activity in [
            AgentActivity::Working,
            AgentActivity::WaitingBackground,
            AgentActivity::WaitingApproval,
            AgentActivity::Idle,
            AgentActivity::Done,
        ] {
            let line = pane_label(
                &PaneStatus::from_activity(AgentClass::Claude, activity, None),
                "Task",
                0,
                false,
                &settings,
                None,
            );
            assert_eq!(line.spans[0].content.trim(), "");
            assert!(!line.spans[2].content.trim().is_empty());
            assert!(!line_text(&line).contains("Claude:"));
        }
    }

    #[test]
    fn done_agent_title_starts_with_the_completion_marker() {
        let settings = AgentIdentifierSettings {
            mode: AgentIdentifierMode::Letter,
            ..AgentIdentifierSettings::default()
        };
        let line = pane_label(
            &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
            "Review auth",
            0,
            false,
            &settings,
            None,
        );

        assert!(line_text(&line).ends_with("[done] X: Review auth"));
        assert!(!line_text(&line).contains("— done"));
    }

    #[test]
    fn unread_bold_targets_only_the_title_and_yields_to_the_done_bell() {
        let line = Line::from(vec![
            Span::raw("icon"),
            Span::raw("activity"),
            Span::raw("title"),
        ]);
        let bolded = apply_unread_title_bold(line, true);

        assert!(!bolded.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(!bolded.spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(bolded.spans[2].style.add_modifier.contains(Modifier::BOLD));
        assert!(should_apply_unread_title_bold(
            &PaneStatus::PlainShell,
            true,
            false
        ));
        assert!(!should_apply_unread_title_bold(
            &PaneStatus::PlainShell,
            true,
            true
        ));
        assert!(!should_apply_unread_title_bold(
            &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
            true,
            false
        ));
    }

    #[test]
    fn goal_owns_the_long_term_slot_before_the_right_now_slot() {
        let settings = AgentIdentifierSettings::default();
        let goal_line = pane_label(
            &PaneStatus::from_activity(
                AgentClass::Codex,
                AgentActivity::Working,
                Some(GoalState::Active),
            ),
            "Goal work",
            0,
            false,
            &settings,
            None,
        );
        let ordinary_line = pane_label(
            &PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Working, None),
            "Ordinary work",
            0,
            false,
            &settings,
            None,
        );

        assert_eq!(goal_line.spans[1].content.trim_end(), "🎯");
        assert_eq!(
            goal_line.spans[2].content.trim(),
            SPINNER_FRAMES[0].to_string()
        );
        assert_eq!(
            UnicodeWidthStr::width(goal_line.spans[1].content.as_ref()),
            crate::status_icons::OBJECTIVE_COLUMN_WIDTH
        );
        // Every row reserves both slots so titles share one start column.
        assert_eq!(ordinary_line.spans.len(), 4);
        assert_eq!(ordinary_line.spans[1].content.trim(), "");
    }

    #[test]
    fn goal_phase_icons_follow_the_configurable_semantic_targets() {
        let settings = AgentIdentifierSettings::default();
        let expected = [
            (GoalState::Active, "🎯"),
            (GoalState::Paused, "⏸️"),
            (GoalState::Blocked, "🚧"),
            (GoalState::UsageLimited, "⌛"),
            (GoalState::Reached, "🏁"),
        ];

        for (goal_state, glyph) in expected {
            let line = pane_label(
                &PaneStatus::from_activity(
                    AgentClass::Codex,
                    AgentActivity::Idle,
                    Some(goal_state),
                ),
                "Goal work",
                0,
                false,
                &settings,
                None,
            );
            assert_eq!(line.spans[1].content.trim_end(), glyph, "{goal_state:?}");
        }
    }

    #[test]
    fn plain_terminal_uses_exact_angular_frames_at_both_activity_cadences() {
        let settings = AgentIdentifierSettings::default();
        let icons = IconSettings::default();

        for (phase, frame_duration_ms) in [
            (TerminalActivityPhase::Fast, TERMINAL_ACTIVITY_FAST_FRAME_MS),
            (TerminalActivityPhase::Slow, TERMINAL_ACTIVITY_SLOW_FRAME_MS),
        ] {
            for (frame_index, expected_frame) in TERMINAL_ACTIVITY_FRAMES.iter().enumerate() {
                let line = pane_label_with_icons(
                    &PaneStatus::PlainShell,
                    "build",
                    PaneLabelContext {
                        elapsed_ms: frame_index as u128 * u128::from(frame_duration_ms),
                        is_title_loading: false,
                        terminal_activity_phase: Some(phase),
                        agent_identifiers: &settings,
                        agent_model: None,
                        icons: &icons,
                        editor_filename: None,
                        progress: &[],
                        has_scheduled_input: false,
                        use_stable_glyphs: false,
                        agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        supplementary: Default::default(),
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        activity_stale: None,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                    },
                );

                assert_eq!(line.spans[2].content.trim(), expected_frame.to_string());
            }
        }

        let inactive = pane_label_with_icons(
            &PaneStatus::PlainShell,
            "build",
            PaneLabelContext {
                elapsed_ms: 0,
                is_title_loading: false,
                terminal_activity_phase: None,
                agent_identifiers: &settings,
                agent_model: None,
                icons: &icons,
                editor_filename: None,
                progress: &[],
                has_scheduled_input: false,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                supplementary: Default::default(),
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                activity_stale: None,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
            },
        );
        assert!(inactive.spans[1].content.trim().is_empty());
    }

    #[test]
    fn row_actions_default_to_normal_icons_and_offer_opt_in_stable_glyphs() {
        let icons = IconSettings::default();
        assert_eq!(
            TreeToolbarAction::Shell.glyph(&icons),
            icons.glyph(IconTarget::Terminal)
        );
        assert_eq!(
            TreeToolbarAction::Editor.glyph(&icons),
            icons.glyph(IconTarget::Editor)
        );
        assert_eq!(
            TreeToolbarAction::Settings.glyph(&icons),
            icons.glyph(IconTarget::ToolbarSettings)
        );
        assert_eq!(
            TreeRowAction::Rename.glyph(&icons, false),
            icons.glyph(IconTarget::RowRename)
        );
        assert_eq!(
            TreeRowAction::MoveUp.glyph(&icons, false),
            icons.glyph(IconTarget::RowMoveUp)
        );
        assert_eq!(
            TreeRowAction::MoveDown.glyph(&icons, false),
            icons.glyph(IconTarget::RowMoveDown)
        );
        assert_eq!(
            TreeRowAction::Close.glyph(&icons, false),
            icons.glyph(IconTarget::RowClose)
        );
        assert_eq!(
            TreeRowAction::Retitle.glyph(&icons, false),
            icons.glyph(IconTarget::RowRetitle)
        );
        for action in TreeRowAction::ALL {
            let glyph = action.glyph(&icons, true);
            assert_eq!(
                UnicodeWidthStr::width(glyph),
                1,
                "{action:?} stable glyph must remain one terminal cell wide"
            );
        }
        assert!(
            UnicodeWidthStr::width(icons.glyph(IconTarget::Terminal))
                < usize::from(TOOLBAR_BUTTON_WIDTH)
        );

        let shell_label = pane_label(
            &PaneStatus::PlainShell,
            "shell",
            0,
            false,
            &AgentIdentifierSettings::default(),
            None,
        );
        assert_eq!(
            shell_label.spans[0].content.trim_end(),
            icons.glyph(IconTarget::Terminal)
        );

        for is_dirty in [false, true] {
            let label = pane_label(
                &PaneStatus::Editor { dirty: is_dirty },
                "notes.md",
                0,
                false,
                &AgentIdentifierSettings::default(),
                None,
            );
            assert_eq!(
                label.spans[0].content.trim_end(),
                icons.glyph(IconTarget::Editor)
            );
            assert_eq!(
                UnicodeWidthStr::width(label.spans[0].content.as_ref()),
                NODE_ICON_COLUMN_WIDTH
            );
        }
    }

    #[test]
    fn toolbar_and_row_controls_use_their_configured_icons() {
        let mut icons = IconSettings::default();
        icons.set(IconTarget::ToolbarSearch, "🔎".to_string());
        icons.set(IconTarget::Project, "🧺".to_string());
        icons.set(IconTarget::Claude, "🦞".to_string());
        icons.set(IconTarget::Codex, "🧬".to_string());
        icons.set(IconTarget::Antigravity, "🪐".to_string());
        icons.set(IconTarget::ToolbarRestructure, "⟳".to_string());
        icons.set(IconTarget::ToolbarSettings, "🔧".to_string());
        icons.set(IconTarget::RowRename, "🖊️".to_string());
        icons.set(IconTarget::RowMoveUp, "⬆️".to_string());
        icons.set(IconTarget::RowMoveDown, "⬇️".to_string());
        icons.set(IconTarget::RowClose, "⛔".to_string());
        icons.set(IconTarget::RowRetitle, "↻".to_string());
        icons.set(IconTarget::RowProjectRestructure, "✦".to_string());

        assert_eq!(
            TreeToolbarAction::Search.glyph(&icons),
            icons.glyph(IconTarget::ToolbarSearch)
        );
        assert_eq!(
            TreeToolbarAction::Project.glyph(&icons),
            icons.glyph(IconTarget::Project)
        );

        assert_eq!(
            TreeToolbarAction::Agent(BuiltinAgentProvider::Claude).glyph(&icons),
            icons.glyph(IconTarget::Claude)
        );
        assert_eq!(
            TreeToolbarAction::Agent(BuiltinAgentProvider::Codex).glyph(&icons),
            icons.glyph(IconTarget::Codex)
        );
        assert_eq!(
            TreeToolbarAction::Agent(BuiltinAgentProvider::Antigravity).glyph(&icons),
            icons.glyph(IconTarget::Antigravity)
        );
        assert_eq!(
            TreeToolbarAction::Restructure.glyph(&icons),
            icons.glyph(IconTarget::ToolbarRestructure)
        );
        assert_eq!(
            TreeToolbarAction::Settings.glyph(&icons),
            icons.glyph(IconTarget::ToolbarSettings)
        );
        assert_eq!(
            TreeRowAction::Rename.glyph(&icons, false),
            icons.glyph(IconTarget::RowRename)
        );
        assert_eq!(
            TreeRowAction::MoveUp.glyph(&icons, false),
            icons.glyph(IconTarget::RowMoveUp)
        );
        assert_eq!(
            TreeRowAction::MoveDown.glyph(&icons, false),
            icons.glyph(IconTarget::RowMoveDown)
        );
        assert_eq!(
            TreeRowAction::Close.glyph(&icons, false),
            icons.glyph(IconTarget::RowClose)
        );
        assert_eq!(
            TreeRowAction::Retitle.glyph(&icons, false),
            icons.glyph(IconTarget::RowRetitle)
        );
        assert_eq!(
            TreeRowAction::ProjectRestructure.glyph(&icons, false),
            icons.glyph(IconTarget::RowProjectRestructure)
        );
    }

    #[test]
    fn background_task_still_running_renders_its_own_configured_activity_icon() {
        let mut icons = IconSettings::default();
        icons.set(IconTarget::BackgroundTaskStillRunning, "🧵".to_string());
        let agent_identifiers = AgentIdentifierSettings::default();

        let label = pane_label_with_icons(
            &PaneStatus::from_activity(
                AgentClass::Claude,
                AgentActivity::BackgroundTaskStillRunning,
                None,
            ),
            "agent",
            PaneLabelContext {
                elapsed_ms: 0,
                is_title_loading: false,
                terminal_activity_phase: None,
                agent_identifiers: &agent_identifiers,
                agent_model: None,
                icons: &icons,
                editor_filename: None,
                progress: &[],
                has_scheduled_input: false,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                supplementary: Default::default(),
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                activity_stale: None,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
            },
        );

        // Activity icon lives in the second fixed-width column (no goal
        // flag present here), distinct from both `WaitingBackground`'s
        // clock and the goal flag -- never reused for this state.
        assert_eq!(label.spans[2].content.trim_end(), "🧵");
        assert_ne!(label.spans[2].content.trim_end(), "🏁");
        assert_ne!(
            label.spans[2].content.trim_end(),
            icons.glyph(IconTarget::WaitingBackground)
        );
    }

    #[test]
    fn editor_label_composes_filename_and_title_only_when_they_differ() {
        // No distinct title yet (a fresh editor's `name` still just is its
        // filename, the pre-restructure default) -- shown plain, no dash.
        let untitled = pane_label(
            &PaneStatus::Editor { dirty: false },
            "notes.md",
            0,
            false,
            &AgentIdentifierSettings::default(),
            Some("notes.md"),
        );
        assert!(line_text(&untitled).trim_end().ends_with("notes.md"));
        assert!(!line_text(&untitled).contains('\u{2014}'));

        // A restructure-authored title distinct from the filename: both
        // must appear, filename first.
        let retitled = pane_label(
            &PaneStatus::Editor { dirty: false },
            "Auth Config Notes",
            0,
            false,
            &AgentIdentifierSettings::default(),
            Some("notes.md"),
        );
        assert!(line_text(&retitled)
            .trim_end()
            .ends_with("notes.md \u{2014} Auth Config Notes"));

        // Dirty marker still lands after the composed text, not the filename alone.
        let dirty = pane_label(
            &PaneStatus::Editor { dirty: true },
            "Auth Config Notes",
            0,
            false,
            &AgentIdentifierSettings::default(),
            Some("notes.md"),
        );
        assert!(line_text(&dirty).trim().ends_with("Auth Config Notes*"));
    }

    #[test]
    fn tree_labels_use_action_columns_until_that_specific_row_is_hovered() {
        let area = Rect::new(0, 0, 40, 8);
        let list = list_area(area);
        let action_strip = TreeRowActionStrip::for_actions(area, usize::from(ROW_ACTION_COUNT))
            .unwrap()
            .area;
        assert_eq!(action_strip.right(), list.right());
        assert_eq!(action_strip.width, ROW_ACTION_TOTAL_WIDTH);

        let mut tree = Tree::new();
        let first_group = tree.add_group(ROOT_ID, "x".repeat(100)).unwrap();
        tree.add_group(ROOT_ID, "y".repeat(100)).unwrap();
        let mut state = TreeState::default();
        let titles_loading = HashSet::new();
        let recently_created = HashMap::new();
        let agent_identifiers = AgentIdentifierSettings::default();
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();

        terminal
            .draw(|frame| {
                render(
                    frame,
                    area,
                    &tree,
                    &mut state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: false,
                        elapsed_ms: 0,
                        terminal_activity_elapsed_ms: 0,
                        current_unix_millis: 0,
                        detection_evidence: None,
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &titles_loading,
                        recently_created: &recently_created,
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: None,
                        transitions: &TreeTransitions::default(),
                        agent_identifiers: &agent_identifiers,
                        agent_models: &HashMap::new(),
                        icons: &IconSettings::default(),
                        row_layout: &TreeRowLayout::default(),
                        workspace_git_statuses: &HashMap::new(),
                        show_worktree_branch_line: true,
                        tree_order: TreeOrder::Manual,
                        show_project_separators: false,
                        sidebar_density: SidebarDensity::default(),
                        use_stable_glyphs: false,
                        agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &HashSet::new(),
                        blocking_errors: None,
                        pane_view: None,
                        cost: None,
                        hover: TreeHoverState::default(),
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        for x in action_strip.x..action_strip.right() {
            assert_eq!(
                buffer[(x, list.y)].symbol(),
                "x",
                "unhovered title did not use available action-strip cell {x}"
            );
        }

        terminal
            .draw(|frame| {
                render(
                    frame,
                    area,
                    &tree,
                    &mut state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: false,
                        elapsed_ms: 0,
                        terminal_activity_elapsed_ms: 0,
                        current_unix_millis: 0,
                        detection_evidence: None,
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &titles_loading,
                        recently_created: &recently_created,
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: None,
                        transitions: &TreeTransitions::default(),
                        agent_identifiers: &agent_identifiers,
                        agent_models: &HashMap::new(),
                        icons: &IconSettings::default(),
                        row_layout: &TreeRowLayout::default(),
                        workspace_git_statuses: &HashMap::new(),
                        show_worktree_branch_line: true,
                        tree_order: TreeOrder::Manual,
                        show_project_separators: false,
                        sidebar_density: SidebarDensity::default(),
                        use_stable_glyphs: false,
                        agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &HashSet::new(),
                        blocking_errors: None,
                        pane_view: None,
                        cost: None,
                        hover: TreeHoverState {
                            node: Some(TreeNodeHit {
                                id: first_group,
                                row: list.y,
                                line: 0,
                            }),
                            show_management_actions: true,
                            ..TreeHoverState::default()
                        },
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        // A group row with management controls shows four actions, flush right.
        let hovered_strip = TreeRowActionStrip::for_actions(
            area,
            applicable_row_actions(&tree, first_group, true).len(),
        )
        .unwrap()
        .area;
        assert_eq!(hovered_strip.right(), list.right());
        assert_eq!(
            buffer[(hovered_strip.x, list.y)].symbol().trim_end(),
            TreeRowAction::Rename.glyph(&IconSettings::default(), false)
        );
        // `TestBackend` deliberately stores one multi-cell terminal print
        // in its origin cell rather than emulating the terminal cursor. The
        // origin run is the authoritative assertion; the direct buffer-diff
        // test below proves it includes every required cleanup space.
        assert_eq!(
            UnicodeWidthStr::width(buffer[(hovered_strip.x, list.y)].symbol()),
            usize::from(ROW_ACTION_WIDTH)
        );
        for x in action_strip.x..action_strip.right() {
            assert_eq!(
                buffer[(x, list.y + 1)].symbol(),
                "y",
                "hovering the first row hid the second row's title at cell {x}"
            );
        }

        terminal
            .draw(|frame| {
                render(
                    frame,
                    area,
                    &tree,
                    &mut state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: false,
                        elapsed_ms: 0,
                        terminal_activity_elapsed_ms: 0,
                        current_unix_millis: 0,
                        detection_evidence: None,
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &titles_loading,
                        recently_created: &recently_created,
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: None,
                        transitions: &TreeTransitions::default(),
                        agent_identifiers: &agent_identifiers,
                        agent_models: &HashMap::new(),
                        icons: &IconSettings::default(),
                        row_layout: &TreeRowLayout::default(),
                        workspace_git_statuses: &HashMap::new(),
                        show_worktree_branch_line: true,
                        tree_order: TreeOrder::Manual,
                        show_project_separators: false,
                        sidebar_density: SidebarDensity::default(),
                        use_stable_glyphs: false,
                        agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &HashSet::new(),
                        blocking_errors: None,
                        pane_view: None,
                        cost: None,
                        hover: TreeHoverState::default(),
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        for x in action_strip.x..action_strip.right() {
            assert_eq!(
                buffer[(x, list.y)].symbol(),
                "x",
                "title did not return after row actions disappeared at cell {x}"
            );
        }
    }

    #[test]
    fn row_action_strip_clears_every_slot_without_forcing_emoji_widths() {
        let area = Rect::new(0, 0, 33, 6);
        let row = 2;
        let mut previous = Buffer::empty(area);
        previous.set_string(
            area.x,
            row,
            "x".repeat(usize::from(area.width)),
            Style::default(),
        );
        let mut next = previous.clone();
        let action_strip =
            TreeRowActionStrip::for_actions(area, usize::from(ROW_ACTION_COUNT)).unwrap();
        action_strip.draw(
            &mut next,
            row,
            &TreeRowAction::ALL,
            theme::selected_style().add_modifier(Modifier::BOLD),
            &IconSettings::default(),
            false,
        );

        let controls_start = list_area(area).right() - ROW_ACTION_WIDTH * ROW_ACTION_COUNT;
        assert_eq!(next[(controls_start - 1, row)].symbol(), "x");

        // Every wide glyph and its cleanup spaces must be emitted as one
        // natural-width print. A terminal advances its cursor through the
        // whole run, so stale title characters cannot survive in its second
        // or third cell.
        let updates = previous.diff(&next);
        assert!(updates
            .iter()
            .all(|(_, _, cell)| cell.diff_option == Default::default()));

        for (action_index, action) in TreeRowAction::ALL.into_iter().enumerate() {
            let action_x = controls_start + action_index as u16 * ROW_ACTION_WIDTH;
            assert_eq!(
                next[(action_x, row)].symbol().trim_end(),
                action.glyph(&IconSettings::default(), false),
                "slot {action_index} did not retain its normal emoji glyph"
            );
            assert_eq!(
                UnicodeWidthStr::width(next[(action_x, row)].symbol()),
                usize::from(ROW_ACTION_WIDTH),
                "slot {action_index} did not include its cleanup spaces"
            );
            assert!(updates
                .iter()
                .any(|(update_x, update_y, _)| { *update_x == action_x && *update_y == row }));
            assert!(updates.iter().any(|(update_x, update_y, cell)| {
                *update_x == action_x
                    && *update_y == row
                    && UnicodeWidthStr::width(cell.symbol()) == usize::from(ROW_ACTION_WIDTH)
            }));

            for covered_offset in 1..ROW_ACTION_WIDTH {
                let covered_cell = &next[(action_x + covered_offset, row)];
                assert_eq!(covered_cell.symbol(), " ");
                assert_eq!(covered_cell.bg, theme::accent_bg());
            }
        }
        assert!(updates.iter().all(|(_, _, cell)| cell.symbol() != "x"));
    }

    #[test]
    fn selected_row_uses_ratatui_native_width_aware_icon_diffing() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "wide icon selection").unwrap();
        let transitions = TreeTransitions::default();
        let recently_created = HashMap::new();
        let mut unselected_state = TreeState::default();
        let unselected = render_tree_buffer(
            &tree,
            &mut unselected_state,
            &transitions,
            &recently_created,
            0,
        );

        let mut selected_state = TreeState::default();
        selected_state.select(vec![group]);
        let selected = render_tree_buffer(
            &tree,
            &mut selected_state,
            &transitions,
            &recently_created,
            0,
        );
        let list = list_area(Rect::new(0, 0, 40, 8));
        let selected_row = list.y;
        let wide_icon_column = (list.x..list.right())
            .find(|&column| UnicodeWidthStr::width(selected[(column, selected_row)].symbol()) > 1)
            .expect("the group icon is a multi-cell glyph");

        assert_eq!(
            selected[(wide_icon_column, selected_row)].diff_option,
            Default::default()
        );
        assert_eq!(
            selected[(wide_icon_column, selected_row)].bg,
            theme::accent_bg(),
        );

        let updates = unselected.diff(&selected);
        assert!(updates
            .iter()
            .any(|(column, row, _)| { *column == wide_icon_column && *row == selected_row }));
        assert!(updates
            .iter()
            .all(|(_, _, cell)| cell.diff_option == Default::default()));
    }

    #[test]
    fn selected_row_extends_through_its_blank_tail_in_compact_and_expanded_sidebars() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "selected group").unwrap();
        let transitions = TreeTransitions::default();
        let recently_created = HashMap::new();

        for width in [33, 65] {
            let area = Rect::new(0, 0, width, 8);
            let mut state = TreeState::default();
            state.select(vec![group]);
            let buffer = render_tree_buffer_in_area(
                &tree,
                &mut state,
                &transitions,
                &recently_created,
                0,
                area,
                false,
            );
            let list = list_area(area);
            let last_cell = &buffer[(list.right().saturating_sub(1), list.y)];

            assert_eq!(
                last_cell.symbol(),
                " ",
                "selection tail was not materialized at width {width}"
            );
            assert_eq!(
                last_cell.bg,
                theme::accent_bg(),
                "selection did not reach the right edge at width {width}"
            );
        }
    }

    #[test]
    fn shared_worktree_rows_keep_agents_together_and_single_agent_compact() {
        let mut tree = Tree::new();
        let project = tree.add_project(PathBuf::from("/test/repository")).unwrap();
        let first = tree
            .add_pane(
                project,
                "first agent",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        let workspace = ilium_core::PaneWorkspace {
            workspace_id: Some("shared-worktree".into()),
            repo_common_dir: PathBuf::from("/test/repository/.git"),
            worktree_root: PathBuf::from("/test/worktree"),
            branch: "agent/shared".into(),
            base_ref: "main".into(),
            base_commit: "abcdef0".into(),
            created_by_ilium: true,
            created_at_unix: 0,
        };
        tree.set_pane_workspace(first, Some(workspace.clone()))
            .unwrap();
        assert_eq!(tree_path(&tree, first), vec![project, first]);
        let worktree = tree.parent_of(first).unwrap();
        assert_eq!(tree_path(&tree, worktree), vec![project, first]);
        let mut state = TreeState::default();
        state.open(vec![project]);
        assert_eq!(
            visible_tree_node_ids(&tree, &state, TreeOrder::Manual),
            vec![project, first]
        );
        let second = tree
            .add_pane(
                project,
                "second agent",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        tree.set_pane_workspace(second, Some(workspace)).unwrap();
        assert_eq!(tree.parent_of(second), Some(worktree));
        assert_eq!(tree_path(&tree, first), vec![project, worktree, first]);
        assert_eq!(
            visible_tree_node_ids(&tree, &state, TreeOrder::Manual),
            vec![project, worktree]
        );
        state.open(vec![project, worktree]);
        assert_eq!(
            visible_tree_node_ids(&tree, &state, TreeOrder::Manual),
            vec![project, worktree, first, second]
        );
        assert!(applicable_row_actions(&tree, worktree, true).is_empty());
        assert!(!applicable_row_actions(&tree, first, true).contains(&TreeRowAction::MoveUp));
        assert!(applicable_row_actions(&tree, first, true).contains(&TreeRowAction::Close));
        // Four real rows must fit: project, checkout and both agents. The
        // small helper's three-row viewport intentionally clips the last one.
        let area = Rect::new(0, 0, 40, 12);
        assert!(list_area(area).height >= 4);
        let buffer = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            false,
        );
        let rendered: String = (0..buffer.area.height)
            .map(|row| buffer_row_text(&buffer, row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("first agent"));
        assert!(rendered.contains("second agent"));
        assert_eq!(
            rendered.matches("agent/shared").count(),
            1,
            "branch belongs on the shared parent only"
        );
        assert!(rendered.contains(IconSettings::default().glyph(IconTarget::WorktreeBranch)));
    }

    #[test]
    fn worktree_branch_line_is_dim_aligned_and_elides_the_middle() {
        let line = worktree_branch_line(
            "agent/fix-very-long-recognizable-suffix",
            "🌿",
            40,
            1,
            SidebarDensity::Standard,
            false,
            NODE_ICON_COLUMN_WIDTH
                + crate::status_icons::OBJECTIVE_COLUMN_WIDTH
                + crate::status_icons::NOW_COLUMN_WIDTH,
        );
        let text = line.to_string();
        assert!(text.starts_with(&" ".repeat(
            1 + NODE_ICON_COLUMN_WIDTH
                + crate::status_icons::OBJECTIVE_COLUMN_WIDTH
                + crate::status_icons::NOW_COLUMN_WIDTH
        )));
        assert!(text.contains("🌿 agent/"));
        assert!(text.contains('…'));
        assert!(text.ends_with("suffix"));
        assert!(UnicodeWidthStr::width(text.as_str()) <= 40 - 2 - 1 - 2);
        assert_eq!(line.spans[2].style.fg, Some(Color::DarkGray));

        let warning = worktree_branch_line(
            "agent/fix",
            "🌿",
            40,
            0,
            SidebarDensity::Compact,
            true,
            NODE_ICON_COLUMN_WIDTH
                + crate::status_icons::OBJECTIVE_COLUMN_WIDTH
                + crate::status_icons::NOW_COLUMN_WIDTH,
        );
        assert_eq!(
            warning.spans.last().map(|span| span.content.as_ref()),
            Some(" !")
        );
        assert_eq!(
            warning.spans.last().and_then(|span| span.style.fg),
            Some(Color::Red)
        );
    }

    #[test]
    fn worktree_branch_line_uses_the_live_checkout_branch() {
        let mut status = WorkspaceGitStatus {
            branch: Some("agent/switched".into()),
            detached: false,
            ahead: 0,
            behind: 0,
            staged: 0,
            modified: 0,
            untracked: 0,
            conflicted: 0,
            upstream: None,
            last_commit_subject: None,
            checked_at_unix_millis: 1,
            full_checked_at_unix_millis: None,
            missing: false,
        };
        assert_eq!(
            displayed_worktree_branch("agent/original", Some(&status)),
            "agent/switched"
        );
        status.detached = true;
        status.branch = None;
        assert_eq!(
            displayed_worktree_branch("agent/original", Some(&status)),
            "detached HEAD"
        );
        status.missing = true;
        assert_eq!(
            displayed_worktree_branch("agent/original", Some(&status)),
            "agent/original"
        );
        assert_eq!(
            displayed_worktree_branch("agent/original", None),
            "agent/original"
        );
    }

    #[test]
    fn project_separator_follows_the_expanded_subtree_and_skips_the_last_project() {
        let mut tree = Tree::new();
        let first_project = tree
            .add_project(PathBuf::from("/tmp/first-project"))
            .unwrap();
        let group = tree.add_group(first_project, "Nested group").unwrap();
        tree.add_pane(group, "Shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let last_project = tree
            .add_project(PathBuf::from("/tmp/last-project"))
            .unwrap();
        let area = Rect::new(0, 0, 40, 9 + u16::from(theme::section_frames_enabled()));
        let list = list_area(area);
        let mut state = TreeState::default();
        state.open(vec![first_project]);
        state.open(vec![first_project, group]);

        let buffer = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            true,
        );

        let separator_y = list.y + 3;
        assert_eq!(state.total_line_count(), 5);
        assert!((list.x..list.right()).all(|x| buffer[(x, separator_y)].symbol() == "─"));
        assert_eq!(state.rendered_at(Position::new(list.x, separator_y)), None);
        assert!(!state.click_at(Position::new(list.x, separator_y)));
        assert_eq!(
            state.rendered_at(Position::new(list.x, separator_y + 1)),
            Some(&[last_project][..])
        );
    }

    fn separator_hit_fixture() -> (Tree, [NodeId; 3], [NodeId; 3]) {
        let mut tree = Tree::new();
        let mut projects = [ROOT_ID; 3];
        let mut panes = [ROOT_ID; 3];
        for index in 0..3 {
            projects[index] = tree
                .add_project(PathBuf::from(format!(
                    "/nonexistent/ilium-separator-hit-{index}"
                )))
                .unwrap();
            panes[index] = tree
                .add_pane(
                    projects[index],
                    format!("shell-{index}"),
                    ilium_core::PaneContentKind::Terminal,
                )
                .unwrap();
        }
        tree.set_pane_workspace(
            panes[1],
            Some(ilium_core::PaneWorkspace {
                workspace_id: Some("separator-hit-test".into()),
                repo_common_dir: PathBuf::from("/nonexistent/ilium-separator-hit-repo/.git"),
                worktree_root: PathBuf::from("/nonexistent/ilium-separator-hit-worktree"),
                branch: "agent/separator-hit".into(),
                base_ref: "main".into(),
                base_commit: "abcdef0".into(),
                created_by_ilium: true,
                created_at_unix: 0,
            }),
        )
        .unwrap();
        (tree, projects, panes)
    }

    #[test]
    fn separator_client_hits_match_literal_rows_status_slots_and_action_anchors() {
        use crate::status_icons::StatusSlot;
        let (tree, projects, panes) = separator_hit_fixture();
        let area = Rect::new(0, 0, 48, 15);
        let list = list_area(area);
        for expanded in [false, true] {
            for separators in [false, true] {
                let mut state = TreeState::default();
                if expanded {
                    for project in projects {
                        state.open(vec![project]);
                    }
                }
                let buffer = render_tree_buffer_in_area(
                    &tree,
                    &mut state,
                    &TreeTransitions::default(),
                    &HashMap::new(),
                    0,
                    area,
                    separators,
                );
                let mut cache = TreeItemCache::default();
                let items = cache.get_or_build(&tree, 1, TreeOrder::Manual, state.opened());
                let expected = match (expanded, separators) {
                    (true, true) => vec![
                        Some((projects[0], 0)),
                        Some((panes[0], 0)),
                        None,
                        Some((projects[1], 0)),
                        Some((panes[1], 0)),
                        Some((panes[1], 1)),
                        None,
                        Some((projects[2], 0)),
                        Some((panes[2], 0)),
                    ],
                    (true, false) => vec![
                        Some((projects[0], 0)),
                        Some((panes[0], 0)),
                        Some((projects[1], 0)),
                        Some((panes[1], 0)),
                        Some((panes[1], 1)),
                        Some((projects[2], 0)),
                        Some((panes[2], 0)),
                    ],
                    (false, true) => vec![
                        Some((projects[0], 0)),
                        None,
                        Some((projects[1], 0)),
                        None,
                        Some((projects[2], 0)),
                    ],
                    (false, false) => vec![
                        Some((projects[0], 0)),
                        Some((projects[1], 0)),
                        Some((projects[2], 0)),
                    ],
                };
                for relative_row in 0..list.height {
                    let row = list.y + relative_row;
                    let expected_hit = expected.get(usize::from(relative_row)).copied().flatten();
                    let hit = node_at_position(
                        items,
                        &state,
                        area,
                        Position::new(list.x, row),
                        separators,
                    );
                    assert_eq!(
                        hit.map(|hit| (hit.id, hit.line)),
                        expected_hit,
                        "expanded {expanded}, separators {separators}, row {relative_row}"
                    );
                    assert_eq!(
                        state
                            .rendered_at(Position::new(list.x, row))
                            .and_then(|path| path.last().copied()),
                        expected_hit.map(|(id, _)| id)
                    );
                    let Some((id, 0)) = expected_hit else {
                        for column in list.x..list.right() {
                            assert!(status_slot_at_position(
                                items,
                                &state,
                                area,
                                Position::new(column, row),
                                SidebarDensity::default(),
                                separators
                            )
                            .is_none());
                        }
                        if expected_hit.is_none() && usize::from(relative_row) < expected.len() {
                            assert!((list.x..list.right())
                                .all(|column| buffer[(column, row)].symbol() == "─"));
                        }
                        continue;
                    };
                    let depth = u16::from(panes.contains(&id));
                    let padding = match SidebarDensity::default() {
                        SidebarDensity::Compact => 0,
                        SidebarDensity::Standard => 1,
                        SidebarDensity::Comfortable => 2,
                    };
                    let label_x = list.x + depth + TREE_EXPAND_SYMBOL_WIDTH + padding;
                    for (slot, offset) in [
                        (StatusSlot::Identity, 0),
                        (StatusSlot::Objective, OBJECTIVE_SLOT_OFFSET),
                        (StatusSlot::Now, NOW_SLOT_OFFSET),
                    ] {
                        let position = Position::new(label_x + offset, row);
                        assert_eq!(
                            status_slot_at_position(
                                items,
                                &state,
                                area,
                                position,
                                SidebarDensity::default(),
                                separators
                            ),
                            Some((id, slot, position))
                        );
                    }
                    let close_x = action_x(&tree, id, area, TreeRowAction::Close, true);
                    assert_eq!(
                        row_action_at(
                            &tree,
                            id,
                            area,
                            hit.unwrap().row,
                            Position::new(close_x, row),
                            true
                        ),
                        Some(TreeRowAction::Close)
                    );
                }
            }
        }
    }

    #[test]
    fn separator_client_hits_refresh_before_render_after_expansion_scroll_and_selection() {
        let (tree, projects, panes) = separator_hit_fixture();
        let area = Rect::new(0, 0, 48, 15);
        let list = list_area(area);
        let mut state = TreeState::default();
        let mut cache = TreeItemCache::default();
        let items = cache.get_or_build(&tree, 1, TreeOrder::Manual, state.opened());
        assert_eq!(
            node_at_position(items, &state, area, Position::new(list.x, list.y + 4), true)
                .map(|hit| hit.id),
            Some(projects[2])
        );
        let _ = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            true,
        );
        for project in projects {
            state.open(vec![project]);
        }
        assert_eq!(
            node_at_position(items, &state, area, Position::new(list.x, list.y + 4), true)
                .map(|hit| (hit.id, hit.line)),
            Some((panes[1], 0))
        );
        let _ = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            true,
        );
        assert!(state.scroll_down(1));
        assert_eq!(
            node_at_position(items, &state, area, Position::new(list.x, list.y), true)
                .map(|hit| hit.id),
            Some(panes[0])
        );
        assert!(
            node_at_position(items, &state, area, Position::new(list.x, list.y + 1), true)
                .is_none()
        );

        // A pending selection scroll is queried without mutating offset or
        // consuming the flag; the next renderer must paint the same rows.
        state.set_item_offset(0);
        state.select(vec![projects[2], panes[2]]);
        let short_area = Rect::new(0, 0, 48, 7 + u16::from(theme::section_frames_enabled()));
        let short_list = list_area(short_area);
        assert_eq!(short_list.height, 3);
        assert_eq!(
            node_at_position(
                items,
                &state,
                short_area,
                Position::new(short_list.x, short_list.y),
                true
            )
            .map(|hit| hit.id),
            Some(projects[2])
        );
        assert_eq!(state.get_offset(), 0);
        let _ = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            short_area,
            true,
        );
        assert_eq!(
            state.rendered_at(Position::new(short_list.x, short_list.y)),
            Some(&[projects[2]][..])
        );
        assert_eq!(
            node_at_position(
                items,
                &state,
                short_area,
                Position::new(short_list.x, short_list.y + 1),
                true
            )
            .map(|hit| hit.id),
            Some(panes[2])
        );
    }

    #[test]
    fn separator_client_hits_exclude_unpainted_rows_and_keep_clipped_worktree_lines() {
        let (tree, projects, panes) = separator_hit_fixture();
        let mut state = TreeState::default();
        for project in projects {
            state.open(vec![project]);
        }
        let mut cache = TreeItemCache::default();
        let items = cache.get_or_build(&tree, 1, TreeOrder::Manual, state.opened());
        // Project B fits; the two-line agent and its bar do not fit after it.
        state.set_item_offset(2);
        let area = Rect::new(0, 0, 48, 7 + u16::from(theme::section_frames_enabled()));
        let list = list_area(area);
        let buffer = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            true,
        );
        assert_eq!(list.height, 3);
        assert_eq!(
            node_at_position(items, &state, area, Position::new(list.x, list.y), true)
                .map(|hit| hit.id),
            Some(projects[1])
        );
        for relative_row in [1, 2] {
            let position = Position::new(list.x, list.y + relative_row);
            assert!(node_at_position(items, &state, area, position, true).is_none());
            // The rightmost cell belongs to the decorative scrollbar.
            assert!((list.x..list.right().saturating_sub(1)).all(|column| buffer
                [(column, position.y)]
                .symbol()
                .trim()
                .is_empty()));
        }
        // Scrolling that same agent to the top permits clipping its first
        // line in a one-line viewport and its branch in a two-line viewport.
        for height in [1, 2] {
            state.set_item_offset(3);
            let clipped_area = Rect::new(0, 0, 48, height + 4);
            let clipped_list = list_area(clipped_area);
            assert_eq!(clipped_list.height, height);
            let _ = render_tree_buffer_in_area(
                &tree,
                &mut state,
                &TreeTransitions::default(),
                &HashMap::new(),
                0,
                clipped_area,
                true,
            );
            for line in 0..height {
                assert_eq!(
                    node_at_position(
                        items,
                        &state,
                        clipped_area,
                        Position::new(clipped_list.x, clipped_list.y + line),
                        true
                    )
                    .map(|hit| (hit.id, hit.line)),
                    Some((panes[1], line))
                );
            }
        }
    }

    #[test]
    fn mixed_tree_rows_hit_both_worktree_lines_and_select_both() {
        let mut tree = Tree::new();
        let group = tree.add_project(PathBuf::from("/tmp/repo")).unwrap();
        let pane = tree
            .add_pane(group, "agent", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        tree.set_pane_workspace(
            pane,
            Some(ilium_core::PaneWorkspace {
                workspace_id: Some("test".into()),
                repo_common_dir: PathBuf::from("/tmp/repo/.git"),
                worktree_root: PathBuf::from("/tmp/worktree"),
                branch: "agent/fix".into(),
                base_ref: "main".into(),
                base_commit: "abcdef0".into(),
                created_by_ilium: true,
                created_at_unix: 0,
            }),
        )
        .unwrap();
        let tail = tree
            .add_pane(group, "tail", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let area = Rect::new(0, 0, 40, 9);
        let list = list_area(area);
        let mut state = TreeState::default();
        state.open(vec![group]);
        state.select(vec![group, pane]);
        let buffer = render_tree_buffer_in_area(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            false,
        );
        let branch_row = buffer_row_text(&buffer, list.y + 2);
        assert!(
            branch_row.contains("agent/fix"),
            "branch row: {branch_row:?}"
        );
        assert!(branch_row.contains("🌿"), "branch row: {branch_row:?}");
        let live_statuses = HashMap::from([(
            pane,
            WorkspaceGitStatus {
                branch: Some("agent/switched".into()),
                detached: false,
                ahead: 0,
                behind: 0,
                staged: 0,
                modified: 0,
                untracked: 0,
                conflicted: 0,
                upstream: None,
                last_commit_subject: None,
                checked_at_unix_millis: 1,
                full_checked_at_unix_millis: None,
                missing: false,
            },
        )]);
        let live = render_tree_buffer_with_branch_visibility(
            &tree,
            &mut state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            (true, &live_statuses, false),
        );
        let live_branch_row = buffer_row_text(&live, list.y + 2);
        assert!(
            live_branch_row.contains("agent/switched"),
            "branch row: {live_branch_row:?}"
        );
        assert!(!live_branch_row.contains("agent/fix"));
        assert_eq!(
            buffer[(list.right() - 1, list.y + 1)].bg,
            theme::accent_bg()
        );
        assert_eq!(
            buffer[(list.right() - 1, list.y + 2)].bg,
            theme::accent_bg()
        );
        let mut hidden_state = TreeState::default();
        hidden_state.open(vec![group]);
        let hidden = render_tree_buffer_with_branch_visibility(
            &tree,
            &mut hidden_state,
            &TreeTransitions::default(),
            &HashMap::new(),
            0,
            area,
            (false, &HashMap::new(), false),
        );
        let row_after_agent = buffer_row_text(&hidden, list.y + 2);
        assert!(row_after_agent.contains("tail"), "{row_after_agent:?}");
        assert!(!row_after_agent.contains("agent/fix"));

        let items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::Standard,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: area.width,
                opened_paths: state.opened(),
                sidebar_files: &Default::default(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        assert_eq!(
            node_at_position(
                &items,
                &state,
                area,
                Position::new(list.x, list.y + 1),
                false
            ),
            Some(TreeNodeHit {
                id: pane,
                row: list.y + 1,
                line: 0
            })
        );
        assert_eq!(
            node_at_position(
                &items,
                &state,
                area,
                Position::new(list.x, list.y + 2),
                false
            ),
            Some(TreeNodeHit {
                id: pane,
                row: list.y + 2,
                line: 1
            })
        );
        assert_eq!(
            node_at_position(
                &items,
                &state,
                area,
                Position::new(list.x, list.y + 3),
                false
            ),
            Some(TreeNodeHit {
                id: tail,
                row: list.y + 3,
                line: 0
            })
        );
        let identity_hit = (list.x..list.x + area.width).find_map(|x| {
            status_slot_at_position(
                &items,
                &state,
                area,
                Position::new(x, list.y + 1),
                SidebarDensity::Standard,
                false,
            )
            .filter(|(id, slot, _)| {
                *id == pane && *slot == crate::status_icons::StatusSlot::Identity
            })
        });
        assert!(
            identity_hit.is_some(),
            "pane identity icon must expose a hover slot"
        );
        assert!(status_slot_at_position(
            &items,
            &state,
            area,
            Position::new(list.x + 6, list.y + 2),
            SidebarDensity::Standard,
            false,
        )
        .is_none());
    }

    #[test]
    fn folder_virtual_rows_resolve_to_the_live_file_path() {
        let root_path = std::env::temp_dir().join(format!(
            "ilium-folder-tree-ui-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root_path);
        std::fs::create_dir_all(root_path.join("nested")).expect("create folder fixture");
        let file_path = root_path.join("nested").join("note.rs");
        std::fs::write(&file_path, "fn main() {}\n").expect("write fixture file");

        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "workspace").unwrap();
        let folder = tree.add_folder(group, root_path.clone()).unwrap();
        let nested_id = virtual_folder_node_id(folder, &root_path.join("nested"));
        let virtual_id = virtual_folder_node_id(folder, &file_path);

        assert_eq!(
            folder_entry(
                &tree,
                virtual_id,
                crate::filesystem::sidebar::prepared_for_test(
                    &tree,
                    &HashSet::from([vec![group, folder], vec![group, folder, nested_id]])
                )
                .view()
            ),
            Some(FolderEntry {
                root_id: folder,
                path: file_path,
                is_directory: false,
                identifier_path: vec![group, folder, nested_id, virtual_id],
            })
        );
        let _ = std::fs::remove_dir_all(root_path);
    }

    #[test]
    fn folder_rows_materialize_only_along_expanded_paths_and_reach_deep_files() {
        let root_path = std::env::temp_dir().join(format!(
            "ilium-lazy-folder-tree-ui-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root_path);
        let nested_path = root_path.join("first").join("second");
        std::fs::create_dir_all(&nested_path).expect("create nested folder fixture");
        let file_path = nested_path.join("deep.rs");
        std::fs::write(&file_path, "fn deep() {}\n").expect("write nested fixture file");

        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "workspace").unwrap();
        let folder = tree.add_folder(group, root_path.clone()).unwrap();
        let first_id = virtual_folder_node_id(folder, &root_path.join("first"));
        let second_id = virtual_folder_node_id(folder, &nested_path);

        let mut opened_paths = HashSet::new();
        let root_items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: crate::filesystem::sidebar::prepared_for_test(&tree, &opened_paths)
                    .view(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        assert!(root_items[0].children()[0].children().is_empty());

        // Collapsed groups build placeholder rows only, so the group itself
        // must be open for its folder's lazily listed children to appear.
        opened_paths.insert(vec![group]);
        opened_paths.insert(vec![group, folder]);
        let first_level_items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: crate::filesystem::sidebar::prepared_for_test(&tree, &opened_paths)
                    .view(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        let first_item = &first_level_items[0].children()[0].children()[0];
        assert_eq!(*first_item.identifier(), first_id);
        assert!(first_item.children().is_empty());

        opened_paths.insert(vec![group, folder, first_id]);
        opened_paths.insert(vec![group, folder, first_id, second_id]);
        let deep_items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: crate::filesystem::sidebar::prepared_for_test(&tree, &opened_paths)
                    .view(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        let deep_file = &deep_items[0].children()[0].children()[0].children()[0].children()[0];
        assert_eq!(
            folder_entry(
                &tree,
                *deep_file.identifier(),
                crate::filesystem::sidebar::prepared_for_test(&tree, &opened_paths).view()
            ),
            Some(FolderEntry {
                root_id: folder,
                path: file_path,
                is_directory: false,
                identifier_path: vec![group, folder, first_id, second_id, *deep_file.identifier()],
            })
        );

        let _ = std::fs::remove_dir_all(root_path);
    }

    #[test]
    fn a_locked_folder_never_shows_children_even_if_its_path_is_marked_open() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "workspace").unwrap();
        let folder = tree.add_folder(group, std::env::temp_dir()).unwrap();
        tree.set_node_locked_closed(folder, true).unwrap();

        // A stale widget path claiming this folder is open must not defeat
        // the lock -- see `build_item`'s `NodeKind::Folder` arm.
        let mut opened_paths = HashSet::new();
        opened_paths.insert(vec![group, folder]);
        let items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: &Default::default(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        let folder_item = &items[0].children()[0];
        assert!(folder_item.children().is_empty());
    }

    #[test]
    fn display_title_picks_short_name_only_below_the_wide_threshold_when_one_exists() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        tree.set_automatic_pane_title(
            pane,
            "Fix Auth Bug In Login Flow",
            Some("Auth Bug".to_string()),
            Some("🔐".to_string()),
        )
        .unwrap();
        let node = tree.get(pane).unwrap();

        assert_eq!(display_title(node, WIDE_TITLE_MIN_COLUMNS - 1), "Auth Bug");
        assert_eq!(
            display_title(node, WIDE_TITLE_MIN_COLUMNS),
            "Fix Auth Bug In Login Flow"
        );
    }

    #[test]
    fn display_title_falls_back_to_name_when_there_is_no_short_form() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let pane = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        tree.rename_node(pane, "manual name", None, None).unwrap();
        let node = tree.get(pane).unwrap();

        assert_eq!(display_title(node, 0), "manual name");
        assert_eq!(display_title(node, WIDE_TITLE_MIN_COLUMNS), "manual name");
    }

    #[test]
    fn pane_label_shows_the_name_normally_when_no_title_inference_is_in_flight() {
        let line = pane_label(
            &PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Idle, None),
            "claude",
            0,
            false,
            &AgentIdentifierSettings::default(),
            None,
        );
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.ends_with("claude"));
    }

    #[test]
    fn pane_label_cycles_through_every_half_hour_clock_for_waiting_background() {
        assert_eq!(BACKGROUND_CLOCK_FRAMES.len(), 24);

        for (frame_index, expected_clock) in BACKGROUND_CLOCK_FRAMES.iter().enumerate() {
            let line = pane_label(
                &PaneStatus::from_activity(
                    AgentClass::Claude,
                    AgentActivity::WaitingBackground,
                    None,
                ),
                "claude",
                frame_index as u128 * BACKGROUND_FRAME_MS,
                false,
                &AgentIdentifierSettings::default(),
                None,
            );
            assert_eq!(line.spans[2].content.trim_end(), expected_clock.to_string());
            assert_eq!(
                UnicodeWidthStr::width(line.spans[2].content.as_ref()),
                crate::status_icons::NOW_COLUMN_WIDTH
            );
        }

        let wrapped = pane_label(
            &PaneStatus::from_activity(AgentClass::Claude, AgentActivity::WaitingBackground, None),
            "claude",
            BACKGROUND_CLOCK_FRAMES.len() as u128 * BACKGROUND_FRAME_MS,
            false,
            &AgentIdentifierSettings::default(),
            None,
        );
        assert_eq!(
            wrapped.spans[2].content.trim_end(),
            BACKGROUND_CLOCK_FRAMES[0].to_string()
        );
    }

    #[test]
    fn scheduled_input_keeps_the_turn_glyph_and_marks_the_long_term_slot() {
        let settings = AgentIdentifierSettings {
            mode: AgentIdentifierMode::FullName,
            ..AgentIdentifierSettings::default()
        };
        let icons = IconSettings::default();
        let line = pane_label_with_icons(
            &PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
            "1h 01m 01s Fix auth",
            PaneLabelContext {
                elapsed_ms: 0,
                is_title_loading: false,
                terminal_activity_phase: None,
                agent_identifiers: &settings,
                agent_model: None,
                icons: &icons,
                editor_filename: None,
                progress: &[],
                has_scheduled_input: true,
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                supplementary: Default::default(),
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                activity_stale: None,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
            },
        );
        assert_eq!(line.spans[1].content.trim_end(), "⏰");
        assert_eq!(line.spans[2].content.trim(), SPINNER_FRAMES[0].to_string());
        assert_eq!(line.spans[3].content, "Claude: 1h 01m 01s Fix auth");
        assert_eq!(human_readable_countdown(3_661_000), "1h 01m 01s");
        assert_eq!(human_readable_countdown(0), "now");
        assert_eq!(human_readable_countdown(61_001), "1m 02s");
    }

    #[test]
    fn pane_label_shows_auto_naming_with_figure_eight_while_title_inference_is_in_flight() {
        let label = |elapsed_ms| {
            let line = pane_label(
                &PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Done, None),
                "claude",
                elapsed_ms,
                true,
                &AgentIdentifierSettings::default(),
                None,
            );
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        let text = label(0);
        assert!(text.contains(AUTO_NAMING_LABEL));
        assert!(!text.contains("claude"));
        assert!(text.ends_with(AUTO_NAMING_FRAMES[0]));
        assert!(!text.chars().any(|c| SPINNER_FRAMES.contains(&c)));
        let later = label(SPINNER_FRAME_MS * 3);
        assert!(later.ends_with(AUTO_NAMING_FRAMES[3]));
    }

    #[test]
    fn recently_created_flash_starts_on_and_alternates_until_the_window_elapses() {
        assert!(is_recently_created_flash_on(0));
        assert!(is_recently_created_flash_on(
            RECENTLY_CREATED_PULSE_PHASE_MS - 1
        ));
        assert!(!is_recently_created_flash_on(
            RECENTLY_CREATED_PULSE_PHASE_MS
        ));
        assert!(!is_recently_created_flash_on(
            RECENTLY_CREATED_PULSE_PHASE_MS * 2 - 1
        ));
        assert!(is_recently_created_flash_on(
            RECENTLY_CREATED_PULSE_PHASE_MS * 2
        ));
        // Once the whole window has elapsed, the flash stops entirely --
        // never re-lights, even on what would otherwise be an "on" phase.
        assert!(!is_recently_created_flash_on(RECENTLY_CREATED_PULSE_MS));
        assert!(!is_recently_created_flash_on(
            RECENTLY_CREATED_PULSE_MS * 10
        ));
    }

    #[test]
    fn apply_recent_pulse_reverses_every_span_only_while_flashing() {
        let line = Line::from(vec![
            Span::styled("> ", Style::new().fg(Color::Gray)),
            Span::raw("shell"),
        ]);

        let unflashed = apply_recent_pulse(line.clone(), false);
        assert!(!unflashed.spans[0]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));

        let flashed = apply_recent_pulse(line, true);
        for span in &flashed.spans {
            assert!(span.style.add_modifier.contains(Modifier::REVERSED));
        }
        // The original fg color survives the flash -- it reverses whatever
        // was already there rather than overwriting it.
        assert_eq!(flashed.spans[0].style.fg, Some(Color::Gray));
    }

    #[test]
    fn build_item_flashes_a_freshly_created_pane_and_leaves_others_alone() {
        // `tui_tree_widget::TreeItem` exposes neither its text nor a style
        // getter, so this asserts through `should_flash` (the same pure
        // decision `build_item` calls) rather than trying to inspect a
        // constructed item's opaque internal style -- `build_tree_items` is
        // still exercised here to prove it doesn't panic on a tree with a
        // `recently_created` entry, and `apply_recent_pulse_reverses_every_span_only_while_flashing`
        // above covers the actual styling once `flash_on` is known.
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let fresh_pane = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let old_pane = tree
            .add_pane(group, "other", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let mut recently_created = HashMap::new();
        recently_created.insert(fresh_pane, 0u128);
        let opened_paths = HashSet::new();

        let items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &recently_created,
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: &Default::default(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );
        assert_eq!(items[0].children().len(), 2);

        assert!(should_flash(fresh_pane, &recently_created, 0));
        assert!(!should_flash(old_pane, &recently_created, 0));
    }

    #[test]
    fn toolbar_hit_testing_maps_each_compact_icon() {
        let area = Rect::new(0, 0, 32, 12);
        for (action, button_area) in toolbar_button_rects(area) {
            assert_eq!(
                toolbar_action_at(area, Position::new(button_area.x, button_area.y)),
                Some(action)
            );
        }
    }

    #[test]
    fn wide_toolbar_exposes_every_registered_agent_provider() {
        let actions: Vec<TreeToolbarAction> = toolbar_button_rects(Rect::new(0, 0, 80, 12))
            .into_iter()
            .map(|(action, _)| action)
            .collect();

        for provider in BuiltinAgentProvider::ALL {
            assert!(actions.contains(&TreeToolbarAction::Agent(provider)));
        }
    }

    #[test]
    fn toolbar_keeps_settings_right_aligned_without_overlapping_left_actions() {
        // `layout::MIN_TREE_WIDTH` (16) with a 1-cell border each side
        // leaves a 14-column-wide toolbar -- room for two left actions (the
        // search button is clipped first, then the project launcher) plus
        // the right-anchored Restructure and Settings buttons.
        let area = Rect::new(0, 0, 16, 12);
        let toolbar = toolbar_area(area);
        assert_eq!(toolbar.width, 14);

        assert_eq!(
            toolbar_action_at(area, Position::new(toolbar.x + 4, toolbar.y)),
            Some(TreeToolbarAction::Project)
        );
        assert_eq!(
            toolbar_action_at(area, Position::new(toolbar.x + 8, toolbar.y)),
            Some(TreeToolbarAction::Restructure)
        );
        assert_eq!(
            toolbar_action_at(area, Position::new(toolbar.x + 12, toolbar.y)),
            Some(TreeToolbarAction::Settings)
        );
        assert_eq!(
            toolbar_action_at(area, Position::new(toolbar.x + 13, toolbar.y)),
            Some(TreeToolbarAction::Settings)
        );

        let buttons = toolbar_button_rects(area);
        let settings_area = buttons
            .iter()
            .find(|(action, _)| *action == TreeToolbarAction::Settings)
            .map(|(_, area)| *area)
            .unwrap();
        assert_eq!(settings_area.right(), toolbar.right());
        for (_, left_area) in buttons
            .iter()
            .filter(|(action, _)| *action != TreeToolbarAction::Settings)
        {
            assert!(left_area.right() <= settings_area.x);
        }
    }

    #[test]
    fn toolbar_is_visible_for_tree_focus_or_footer_hover() {
        set_tree_toolbar_always_visible(false);
        assert!(is_toolbar_visible(true, false));
        assert!(is_toolbar_visible(false, true));
        assert!(is_toolbar_visible(true, true));
        assert!(!is_toolbar_visible(false, false));

        set_tree_toolbar_always_visible(true);
        assert!(is_toolbar_visible(false, false));
        set_tree_toolbar_always_visible(false);
    }

    #[test]
    fn row_action_hit_testing_uses_right_edge_of_hovered_row() {
        let area = Rect::new(0, 0, 33, 20);
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        let shell = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();

        let controls_start = list_area(area).right()
            - ROW_ACTION_WIDTH * applicable_row_actions(&tree, shell, true).len() as u16;
        for (index, expected_action) in applicable_row_actions(&tree, shell, true)
            .iter()
            .copied()
            .enumerate()
        {
            for slot_offset in 0..ROW_ACTION_WIDTH {
                assert_eq!(
                    row_action_at(
                        &tree,
                        shell,
                        area,
                        5,
                        Position::new(
                            controls_start + index as u16 * ROW_ACTION_WIDTH + slot_offset,
                            5,
                        ),
                        true,
                    ),
                    Some(expected_action),
                    "slot cell {slot_offset} did not map to {expected_action:?}",
                );
            }
        }
        assert_eq!(
            row_action_at(
                &tree,
                shell,
                area,
                4,
                Position::new(controls_start, 5),
                true
            ),
            None
        );
    }

    #[test]
    fn row_action_strip_requires_its_complete_minimum_width() {
        let too_narrow = Rect::new(0, 0, ROW_ACTION_TOTAL_WIDTH + 1, 8);
        let exact_width = Rect::new(0, 0, ROW_ACTION_TOTAL_WIDTH + 2, 8);

        assert_eq!(list_area(too_narrow).width, ROW_ACTION_TOTAL_WIDTH - 1);
        assert!(
            TreeRowActionStrip::for_actions(too_narrow, usize::from(ROW_ACTION_COUNT)).is_none()
        );
        assert_eq!(list_area(exact_width).width, ROW_ACTION_TOTAL_WIDTH);
        assert_eq!(
            TreeRowActionStrip::for_actions(exact_width, usize::from(ROW_ACTION_COUNT))
                .unwrap()
                .area
                .width,
            ROW_ACTION_TOTAL_WIDTH,
        );
    }

    #[test]
    fn row_action_hit_testing_excludes_retitle_for_a_group_or_editor_row() {
        let area = Rect::new(0, 0, 33, 20);
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        let editor = tree
            .add_pane(group, "notes.md", ilium_core::PaneContentKind::Editor)
            .unwrap();

        // A group or editor row has no `Retitle`, so its strip is one slot
        // narrower and flush right: the cell where `Retitle` would sit on an
        // eligible row is now `Close`, never a `Rename` shifted into it, and
        // the cell left of the strip is dead.
        let right = list_area(area).right();
        let strip_start = right - ROW_ACTION_WIDTH * 4;
        for id in [group, editor] {
            assert_eq!(
                row_action_at(&tree, id, area, 5, Position::new(right - 1, 5), true),
                Some(TreeRowAction::Close),
                "the rightmost cell of a group/editor strip is Close"
            );
            assert_eq!(
                row_action_at(&tree, id, area, 5, Position::new(strip_start - 1, 5), true),
                None
            );
            assert_eq!(
                row_action_at(&tree, id, area, 5, Position::new(strip_start, 5), true),
                Some(TreeRowAction::Rename)
            );
        }
    }

    #[test]
    fn row_management_actions_are_hidden_without_hiding_close_or_retitle() {
        let area = Rect::new(0, 0, 33, 20);
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        let shell = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();

        assert_eq!(
            applicable_row_actions(&tree, shell, false),
            &[TreeRowAction::Close, TreeRowAction::Retitle],
        );
        // Close and Retitle are both stuck to the right edge, Retitle last.
        let right = list_area(area).right();
        assert_eq!(
            row_action_at(&tree, shell, area, 5, Position::new(right - 1, 5), false),
            Some(TreeRowAction::Retitle),
        );
        assert_eq!(
            row_action_at(
                &tree,
                shell,
                area,
                5,
                Position::new(right - ROW_ACTION_WIDTH - 1, 5),
                false
            ),
            Some(TreeRowAction::Close),
        );
        assert_eq!(
            row_action_at(
                &tree,
                shell,
                area,
                5,
                Position::new(right - 2 * ROW_ACTION_WIDTH - 1, 5),
                false
            ),
            None,
            "nothing is clickable left of the two-slot strip"
        );
    }

    #[test]
    fn ask_for_update_row_action_is_offered_only_for_project_rows() {
        let mut tree = Tree::new();
        let project = tree
            .add_project(std::path::PathBuf::from("/tmp/ask-for-update-row"))
            .unwrap();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        let shell = tree
            .add_pane(group, "shell", ilium_core::PaneContentKind::Terminal)
            .unwrap();

        for show_management_actions in [false, true] {
            assert!(
                applicable_row_actions(&tree, project, show_management_actions)
                    .contains(&TreeRowAction::AskForUpdate),
                "a project row always offers the shortcut, management toggle notwithstanding"
            );
            assert!(
                !applicable_row_actions(&tree, group, show_management_actions)
                    .contains(&TreeRowAction::AskForUpdate)
            );
            assert!(
                !applicable_row_actions(&tree, shell, show_management_actions)
                    .contains(&TreeRowAction::AskForUpdate)
            );
        }
    }

    #[test]
    fn node_hit_testing_excludes_blank_rows_below_the_tree() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        let pane = tree
            .add_pane(group, "pane", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let mut state = TreeState::default();
        state.open(vec![group]);
        let area = Rect::new(0, 0, 32, 12);
        let list = list_area(area);
        let opened_paths = HashSet::new();
        let items = build_tree_items(
            &tree,
            TreeItemBuildContext {
                pane_placeholders: None,
                visibility: None,
                custom_agent_labels: None,
                layout: None,
                elapsed_ms: 0,
                terminal_activity_elapsed_ms: 0,
                current_unix_millis: 0,
                detection_evidence: None,
                titles_loading: &HashSet::new(),
                recently_created: &HashMap::new(),
                terminal_activity: &TerminalActivityTracker::default(),
                focused_pane_id: None,
                agent_identifiers: &AgentIdentifierSettings::default(),
                agent_models: &HashMap::new(),
                icons: &IconSettings::default(),
                workspace_git_statuses: &HashMap::new(),
                show_worktree_branch_line: true,
                tree_order: TreeOrder::Manual,
                cost_ranks: &HashMap::new(),
                cost: None,
                sidebar_density: SidebarDensity::default(),
                use_stable_glyphs: false,
                agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                attention_progress_reports: true,
                custom_status_rules: None,
                screen_observations: None,
                screen_pane_id: None,
                icon_motion: crate::config::MotionLevel::Full,
                attention_running_indicator:
                    crate::agent_monitoring::AttentionRunningIndicator::default(),
                show_inferred_title_icons: false,
                frozen_panes: &HashSet::new(),
                blocking_errors: None,
                pane_view: None,
                panel_width: 0,
                opened_paths: &opened_paths,
                sidebar_files: &Default::default(),
                chatroom_projects: &HashSet::new(),
                resources: None,
                panes: &HashMap::new(),
            },
        );

        assert_eq!(
            node_at_position(&items, &state, area, Position::new(list.x, list.y), false),
            Some(TreeNodeHit {
                id: group,
                row: list.y,
                line: 0,
            })
        );
        assert_eq!(
            node_at_position(
                &items,
                &state,
                area,
                Position::new(list.x, list.y + 1),
                false
            ),
            Some(TreeNodeHit {
                id: pane,
                row: list.y + 1,
                line: 0,
            })
        );
        assert_eq!(
            node_at_position(
                &items,
                &state,
                area,
                Position::new(list.x, list.y + 2),
                false
            ),
            None
        );
    }

    #[test]
    fn tree_item_cache_only_rebuilds_when_the_version_changes() {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "group").unwrap();
        tree.add_pane(group, "pane", ilium_core::PaneContentKind::Terminal)
            .unwrap();

        let mut cache = TreeItemCache::default();
        let opened_paths = HashSet::new();
        let first = cache
            .get_or_build(&tree, 1, TreeOrder::Manual, &opened_paths)
            .len();
        assert_eq!(first, 1);

        // A second call at the same version returns the same cached
        // shape without needing the tree to still be reachable/unchanged
        // in any way this test can observe from the outside -- the real
        // guarantee (no rebuild happened) is covered by
        // `App::tree_node_at` being safe to call every mouse-move; this
        // just pins the observable contract (stable length per version).
        let second = cache
            .get_or_build(&tree, 1, TreeOrder::Manual, &opened_paths)
            .len();
        assert_eq!(second, 1);

        // A second top-level group (not a second pane nested under the same
        // one) so the rebuilt top-level item count actually differs from
        // `first`/`second` -- if `get_or_build` never rebuilt on the new
        // version, this would still (wrongly) report 1.
        let mut new_tree = Tree::new();
        new_tree.add_group(ROOT_ID, "group").unwrap();
        new_tree.add_group(ROOT_ID, "group-2").unwrap();
        let third = cache
            .get_or_build(&new_tree, 2, TreeOrder::Manual, &opened_paths)
            .len();
        assert_eq!(third, 2);
    }

    #[test]
    fn tree_item_cache_rebuilds_when_order_changes_at_the_same_tree_version() {
        let mut tree = Tree::new();
        let zebra = tree.add_group(ROOT_ID, "Zebra").unwrap();
        let alpha = tree.add_group(ROOT_ID, "alpha").unwrap();
        let mut cache = TreeItemCache::default();
        let opened_paths = HashSet::new();

        let manual_ids: Vec<NodeId> = cache
            .get_or_build(&tree, 1, TreeOrder::Manual, &opened_paths)
            .iter()
            .map(|item| *item.identifier())
            .collect();
        let alphabetical_ids: Vec<NodeId> = cache
            .get_or_build(&tree, 1, TreeOrder::NameAscending, &opened_paths)
            .iter()
            .map(|item| *item.identifier())
            .collect();

        assert_eq!(manual_ids, [zebra, alpha]);
        assert_eq!(alphabetical_ids, [alpha, zebra]);
    }

    #[test]
    fn collapsed_groups_build_placeholders_and_opening_one_rebuilds_the_cache() {
        let mut tree = Tree::new();
        let project = tree.add_group(ROOT_ID, "project").unwrap();
        let nested = tree.add_group(project, "nested").unwrap();
        let pane = tree
            .add_pane(nested, "pane", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let mut cache = TreeItemCache::default();
        let mut opened_paths = HashSet::new();

        let collapsed = cache.get_or_build(&tree, 1, TreeOrder::Manual, &opened_paths);
        let placeholder = &collapsed[0].children()[0];
        assert_eq!(*placeholder.identifier(), nested);
        assert!(placeholder.children().is_empty());

        // Same tree version; only the open set changed.
        opened_paths.insert(vec![project]);
        opened_paths.insert(vec![project, nested]);
        let opened = cache.get_or_build(&tree, 1, TreeOrder::Manual, &opened_paths);
        let nested_item = &opened[0].children()[0];
        assert_eq!(*nested_item.identifier(), nested);
        assert_eq!(*nested_item.children()[0].identifier(), pane);
    }

    #[test]
    fn any_recently_created_within_window_reflects_the_flash_window() {
        let mut recently_created = HashMap::new();
        assert!(!any_recently_created_within_window(&recently_created, 0));

        recently_created.insert(NodeId(0), 0u128);
        assert!(any_recently_created_within_window(&recently_created, 0));
        assert!(!any_recently_created_within_window(
            &recently_created,
            RECENTLY_CREATED_PULSE_MS
        ));
    }
}

/// Row chrome that belongs to the agent-cost feature: where the hover
/// buttons sit, how far the hover highlight reaches, and where the spend
/// indicators are drawn relative to both.
#[cfg(test)]
mod cost_indicator_tests {
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    use super::*;
    use crate::cost_model::CostLevel;
    use crate::cost_settings::{CostDisplay, CostRow, CostSettings};
    use crate::cost_tracker::{CostOverlay, RowCost};

    const AREA: Rect = Rect::new(0, 0, 44, 10);

    struct Fixture {
        tree: Tree,
        group: NodeId,
        shell: NodeId,
        second_shell: NodeId,
    }

    fn fixture() -> Fixture {
        let mut tree = Tree::new();
        let group = tree.add_group(ROOT_ID, "work").unwrap();
        let shell = tree
            .add_pane(
                group,
                "a-shell-with-a-rather-long-title",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        let second_shell = tree
            .add_pane(
                group,
                "another-long-named-shell-pane",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        Fixture {
            tree,
            group,
            shell,
            second_shell,
        }
    }

    fn row_cost(level: usize, usd: f64) -> RowCost {
        RowCost {
            level: Some(CostLevel::new(level)),
            amount: usd,
            is_lower_bound: false,
            burn_per_hour: 0.0,
            spark: "▁▃█".to_owned(),
            is_spike: false,
            is_over_budget: false,
            is_loading: false,
            is_unavailable: false,
        }
    }

    fn overlay(settings: CostSettings, rows: &[(NodeId, RowCost)]) -> CostOverlay {
        CostOverlay {
            settings,
            rows: rows.iter().cloned().collect(),
            ..CostOverlay::default()
        }
    }

    fn render_frame(
        tree: &Tree,
        hover: TreeHoverState,
        cost: Option<&CostOverlay>,
        tree_order: TreeOrder,
    ) -> (Buffer, TreeState<NodeId>) {
        let mut state = TreeState::default();
        state.open(vec![tree.children_of(ROOT_ID).unwrap()[0]]);
        let titles_loading = HashSet::new();
        let recently_created = HashMap::new();
        let mut terminal = Terminal::new(TestBackend::new(AREA.width, AREA.height)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    AREA,
                    tree,
                    &mut state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: false,
                        elapsed_ms: 0,
                        terminal_activity_elapsed_ms: 0,
                        current_unix_millis: 0,
                        detection_evidence: None,
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &titles_loading,
                        recently_created: &recently_created,
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: None,
                        transitions: &TreeTransitions::default(),
                        agent_identifiers: &AgentIdentifierSettings::default(),
                        agent_models: &HashMap::new(),
                        icons: &IconSettings::default(),
                        row_layout: &TreeRowLayout::default(),
                        workspace_git_statuses: &HashMap::new(),
                        show_worktree_branch_line: true,
                        tree_order,
                        show_project_separators: false,
                        sidebar_density: SidebarDensity::default(),
                        use_stable_glyphs: false,
                        agent_monitoring_mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &HashSet::new(),
                        blocking_errors: None,
                        pane_view: None,
                        cost,
                        hover,
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                );
            })
            .unwrap();
        (terminal.backend().buffer().clone(), state)
    }

    fn hover_on(id: NodeId, row: u16) -> TreeHoverState {
        TreeHoverState {
            node: Some(TreeNodeHit { id, row, line: 0 }),
            ..TreeHoverState::default()
        }
    }

    fn row_text(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().to_owned())
            .collect()
    }

    /// Screen row of `id` in a rendered frame.
    fn row_of(state: &TreeState<NodeId>, id: NodeId) -> u16 {
        state
            .rendered_rows()
            .find(|(identifier, _, _)| identifier.last() == Some(&id))
            .map(|(_, first_row, _)| first_row)
            .expect("the row is rendered")
    }

    #[test]
    fn hover_highlight_covers_the_whole_row_and_only_that_row() {
        let fixture = fixture();
        let (_, state) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            None,
            TreeOrder::Manual,
        );
        let row = row_of(&state, fixture.shell);
        let (buffer, _) = render_frame(
            &fixture.tree,
            hover_on(fixture.shell, row),
            None,
            TreeOrder::Manual,
        );
        let list = list_area(AREA);
        let mut covered_until = list.x;
        for x in list.x..list.right() {
            // Cells a wide glyph spills into carry no style of their own.
            if x < covered_until {
                continue;
            }
            covered_until = x
                + (unicode_width::UnicodeWidthStr::width(buffer[(x, row)].symbol()) as u16).max(1);
            assert_eq!(
                buffer[(x, row)].bg,
                theme::accent_bg(),
                "hover highlight is missing at column {x} of the hovered row"
            );
        }
        let other = row_of(&state, fixture.second_shell);
        for x in list.x..list.right() {
            assert_ne!(
                buffer[(x, other)].bg,
                theme::accent_bg(),
                "an unhovered row was highlighted at column {x}"
            );
        }
    }

    #[test]
    fn close_and_retitle_are_flush_right_and_adjacent() {
        let fixture = fixture();
        let (_, state) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            None,
            TreeOrder::Manual,
        );
        let row = row_of(&state, fixture.shell);
        let (buffer, _) = render_frame(
            &fixture.tree,
            hover_on(fixture.shell, row),
            None,
            TreeOrder::Manual,
        );
        let right = list_area(AREA).right();
        let icons = IconSettings::default();
        assert_eq!(
            buffer[(right - ROW_ACTION_WIDTH, row)].symbol().trim_end(),
            TreeRowAction::Retitle.glyph(&icons, false),
            "retitle is the rightmost control"
        );
        assert_eq!(
            buffer[(right - 2 * ROW_ACTION_WIDTH, row)]
                .symbol()
                .trim_end(),
            TreeRowAction::Close.glyph(&icons, false),
            "close sits immediately left of retitle"
        );
        assert!(
            !row_text(&buffer, row)[..usize::from(right - 2 * ROW_ACTION_WIDTH)]
                .contains(TreeRowAction::Close.glyph(&icons, false)),
            "no control is centred in the row"
        );
    }

    #[test]
    fn hovered_meter_sits_immediately_left_of_the_buttons() {
        let fixture = fixture();
        let cost = overlay(
            CostSettings::default(),
            &[(fixture.shell, row_cost(2, 6.0))],
        );
        let (_, state) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::Manual,
        );
        let row = row_of(&state, fixture.shell);

        let (idle, _) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::Manual,
        );
        assert!(
            !row_text(&idle, row).contains('▰'),
            "meter is hover-only by default"
        );

        let (hovered, _) = render_frame(
            &fixture.tree,
            hover_on(fixture.shell, row),
            Some(&cost),
            TreeOrder::Manual,
        );
        let strip_x = list_area(AREA).right() - 2 * ROW_ACTION_WIDTH;
        let text: Vec<String> = (0..AREA.width)
            .map(|x| hovered[(x, row)].symbol().to_owned())
            .collect();
        // Five meter cells, one blank column, then the first button.
        let meter: String = text[usize::from(strip_x - 6)..usize::from(strip_x - 1)].concat();
        assert_eq!(meter, "▰▰▰▱▱", "row: {}", row_text(&hovered, row));
        assert_eq!(text[usize::from(strip_x - 1)], " ");
        assert_eq!(
            hovered[(strip_x - 6, row)].bg,
            theme::accent_bg(),
            "drawn on the highlight"
        );
    }

    #[test]
    fn always_visible_indicators_end_at_the_right_edge_without_hover() {
        let fixture = fixture();
        let mut settings = CostSettings::default();
        settings.adjust(CostRow::Visibility(CostDisplay::Meter), 0);
        let cost = overlay(
            settings,
            &[
                (fixture.shell, row_cost(0, 0.2)),
                (fixture.second_shell, row_cost(4, 80.0)),
            ],
        );
        let (_, state) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            None,
            TreeOrder::Manual,
        );
        let (buffer, _) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::Manual,
        );
        let right = list_area(AREA).right();
        for (id, expected) in [(fixture.shell, "▰▱▱▱▱"), (fixture.second_shell, "▰▰▰▰▰")]
        {
            let row = row_of(&state, id);
            let meter: String = (right - 5..right)
                .map(|x| buffer[(x, row)].symbol().to_owned())
                .collect();
            assert_eq!(meter, expected, "row: {}", row_text(&buffer, row));
        }
    }

    #[test]
    fn group_rows_show_their_total_only_when_group_totals_are_enabled() {
        let fixture = fixture();
        let mut settings = CostSettings::default();
        settings.adjust(CostRow::Display(CostDisplay::Meter), 0);
        let rows = [(fixture.group, row_cost(3, 12.4))];
        let (_, state) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            None,
            TreeOrder::Manual,
        );
        let group_row = row_of(&state, fixture.group);

        let off = overlay(settings.clone(), &rows);
        let (buffer, _) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&off),
            TreeOrder::Manual,
        );
        assert!(!row_text(&buffer, group_row).contains("$12.4"));

        settings.adjust(CostRow::Display(CostDisplay::GroupTotals), 0);
        settings.adjust(CostRow::Visibility(CostDisplay::GroupTotals), 0);
        let on = overlay(settings, &rows);
        let (buffer, _) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&on),
            TreeOrder::Manual,
        );
        assert!(row_text(&buffer, group_row).trim_end().contains("▆ $12.4"));
    }

    #[test]
    fn total_appears_in_the_panel_title_when_enabled() {
        let fixture = fixture();
        let mut settings = CostSettings::default();
        settings.adjust(CostRow::Display(CostDisplay::HeaderTotal), 0);
        settings.adjust(CostRow::Visibility(CostDisplay::HeaderTotal), 0);
        let mut cost = overlay(settings, &[(fixture.shell, row_cost(1, 52.3))]);
        cost.agent_count = 1;
        cost.total_amount = 52.3;
        let (buffer, _) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::Manual,
        );
        assert!(
            row_text(&buffer, 0).contains("Σ $52.3"),
            "title: {}",
            row_text(&buffer, 0)
        );
    }

    #[test]
    fn cost_order_lists_the_most_expensive_agent_first() {
        let fixture = fixture();
        let mut cost = overlay(
            CostSettings::default(),
            &[
                (fixture.shell, row_cost(0, 1.0)),
                (fixture.second_shell, row_cost(3, 30.0)),
            ],
        );
        cost.ranks = cost
            .rows
            .iter()
            .map(|(id, row)| (*id, row.amount))
            .collect();
        let (_, manual) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::Manual,
        );
        assert!(row_of(&manual, fixture.shell) < row_of(&manual, fixture.second_shell));
        let (_, by_cost) = render_frame(
            &fixture.tree,
            TreeHoverState::default(),
            Some(&cost),
            TreeOrder::CostDescending,
        );
        assert!(row_of(&by_cost, fixture.second_shell) < row_of(&by_cost, fixture.shell));
    }
}

#[cfg(test)]
mod attention_button_tests {
    use super::*;

    #[test]
    fn the_button_row_is_absent_until_reserved() {
        set_attention_button_reserved(false);
        let area = Rect::new(0, 0, 40, 20);
        assert_eq!(attention_button_area(area), None);
        let list_without = list_area(area);
        let toolbar_without = toolbar_area(area);

        set_attention_button_reserved(true);
        let button = attention_button_area(area).expect("a tall panel holds the button row");
        assert_eq!(button.height, 1);
        assert_eq!(list_area(area).height + 1, list_without.height);
        assert_eq!(toolbar_area(area), toolbar_without);

        set_attention_button_reserved(false);
        assert_eq!(list_area(area), list_without);
    }

    #[test]
    fn the_button_sits_between_the_list_and_the_toolbar() {
        set_attention_button_reserved(true);
        let area = Rect::new(0, 0, 40, 20);
        let button = attention_button_area(area).unwrap();
        assert_eq!(list_area(area).bottom(), button.y);
        assert!(button.bottom() <= toolbar_area(area).y);
        assert_eq!(button.width, list_area(area).width);
        set_attention_button_reserved(false);
    }

    #[test]
    fn large_attention_buttons_reserve_three_rows_without_moving_the_toolbar() {
        set_attention_button_reserved(true);
        set_attention_button_large(false);
        let area = Rect::new(0, 0, 40, 20);
        let toolbar = toolbar_area(area);
        let compact_list = list_area(area);
        set_attention_button_large(true);
        let button = attention_button_area(area).unwrap();
        assert_eq!(button.height, 3);
        assert_eq!(list_area(area).height + 2, compact_list.height);
        assert_eq!(toolbar_area(area), toolbar);
        assert_eq!(list_area(area).bottom(), button.y);
        set_attention_button_large(false);
        set_attention_button_reserved(false);
    }

    #[test]
    fn activity_filter_keeps_chatroom_for_an_active_project() {
        let mut tree = Tree::new();
        let project = tree
            .add_project(std::path::PathBuf::from("/activity-test"))
            .unwrap();
        let pane = tree
            .add_pane(project, "active", ilium_core::PaneContentKind::Terminal)
            .unwrap();
        let visible = crate::tree_activity_projection::visible_nodes(&tree, &HashSet::from([pane]));
        let opened = HashSet::from([vec![project]]);
        let ranks = HashMap::new();
        let sidebar = Default::default();
        let chatrooms = HashSet::from([project]);
        let mut cache = TreeItemCache::default();
        let items = cache.get_or_build_ranked(
            &tree,
            1,
            TreeOrder::Manual,
            &opened,
            (&ranks, 0),
            (&sidebar, &chatrooms, None, Some(&visible)),
        );
        assert_eq!(items.len(), 1);
        assert!(items[0]
            .children()
            .iter()
            .any(|child| *child.identifier() == chatroom_node_id(project)));
        assert!(items[0]
            .children()
            .iter()
            .any(|child| *child.identifier() == pane));
    }

    #[test]
    fn a_panel_too_short_for_the_row_keeps_its_old_layout() {
        set_attention_button_reserved(true);
        let area = Rect::new(0, 0, 40, 5);
        assert_eq!(attention_button_area(area), None);
        set_attention_button_reserved(false);
    }
}

/// Window composition (P09) must be invisible: every frame equals the frame
/// that composes all pane labels, across scroll, selection, hover, layout and
/// every row input that changes between frames.
#[cfg(test)]
mod window_composition_tests {
    use std::time::Instant;

    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    use super::*;

    /// Restores full window composition even when an assertion fails.
    struct ComposeAllGuard;
    impl Drop for ComposeAllGuard {
        fn drop(&mut self) {
            set_compose_all_pane_labels(false);
        }
    }

    struct Variant {
        area: Rect,
        separators: bool,
        branch_line: bool,
        density: SidebarDensity,
        layout: TreeRowLayout,
        hover: Option<TreeNodeHit>,
        focused: bool,
        elapsed_ms: u128,
        mode: crate::agent_monitoring::AgentMonitoringMode,
        use_stable_glyphs: bool,
        frozen: HashSet<NodeId>,
        titles_loading: HashSet<NodeId>,
        focused_pane_id: Option<NodeId>,
        current_unix_millis: u64,
    }

    impl Default for Variant {
        fn default() -> Self {
            Self {
                area: Rect::new(0, 0, 48, 16),
                separators: true,
                branch_line: true,
                density: SidebarDensity::Standard,
                layout: TreeRowLayout::default(),
                hover: None,
                focused: true,
                elapsed_ms: 1_234,
                mode: crate::agent_monitoring::AgentMonitoringMode::Normal,
                use_stable_glyphs: false,
                frozen: HashSet::new(),
                titles_loading: HashSet::new(),
                focused_pane_id: None,
                current_unix_millis: 0,
            }
        }
    }

    fn workspace(branch: &str) -> ilium_core::PaneWorkspace {
        ilium_core::PaneWorkspace {
            workspace_id: Some(branch.into()),
            repo_common_dir: PathBuf::from("/test/repository/.git"),
            worktree_root: PathBuf::from(format!("/test/{branch}")),
            branch: branch.into(),
            base_ref: "main".into(),
            base_commit: "abcdef0".into(),
            created_by_ilium: true,
            created_at_unix: 0,
        }
    }

    /// Two projects, three groups, mixed statuses, compact worktree panes
    /// with a second branch line, and enough rows to scroll.
    fn many_row_tree() -> (Tree, Vec<Vec<NodeId>>, Vec<NodeId>) {
        let mut tree = Tree::new();
        let project = tree.add_project(PathBuf::from("/test/repository")).unwrap();
        let mut opened = vec![vec![project]];
        let mut panes = Vec::new();
        for group_number in 0..3 {
            let group = tree
                .add_group(project, format!("group {group_number}"))
                .unwrap();
            opened.push(vec![project, group]);
            for pane_number in 0..9 {
                let pane = tree
                    .add_pane(
                        group,
                        format!("pane {group_number}-{pane_number}"),
                        ilium_core::PaneContentKind::Terminal,
                    )
                    .unwrap();
                let status = match pane_number % 4 {
                    0 => PaneStatus::from_activity(
                        AgentClass::Codex,
                        AgentActivity::Working,
                        Some(ilium_core::GoalState::Active),
                    ),
                    1 => PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Done, None),
                    2 => PaneStatus::from_activity(
                        AgentClass::Claude,
                        AgentActivity::WaitingApproval,
                        None,
                    ),
                    _ => PaneStatus::PlainShell,
                };
                tree.set_pane_status(pane, status).unwrap();
                if pane_number % 3 == 1 {
                    tree.set_pane_workspace(
                        pane,
                        Some(workspace(&format!("agent/{group_number}-{pane_number}"))),
                    )
                    .unwrap();
                }
                panes.push(pane);
            }
        }
        let second = tree.add_project(PathBuf::from("/test/second")).unwrap();
        opened.push(vec![second]);
        for pane_number in 0..4 {
            panes.push(
                tree.add_pane(
                    second,
                    format!("second {pane_number}"),
                    ilium_core::PaneContentKind::Terminal,
                )
                .unwrap(),
            );
        }
        (tree, opened, panes)
    }

    fn render_variant(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        variant: &Variant,
        compose_all: bool,
    ) -> (Buffer, PaintedTreeRows) {
        set_compose_all_pane_labels(compose_all);
        let agent_identifiers = AgentIdentifierSettings::default();
        let transitions = TreeTransitions::default();
        let workspace_git_statuses = HashMap::new();
        let mut terminal =
            Terminal::new(TestBackend::new(variant.area.width, variant.area.height)).unwrap();
        let mut painted = None;
        terminal
            .draw(|frame| {
                painted = Some(render(
                    frame,
                    variant.area,
                    tree,
                    state,
                    TreeRenderOptions {
                        visibility: None,
                        toolbar_layout: &Default::default(),
                        custom_toolbar_profiles: None,
                        custom_toolbar_selected: None,
                        custom_toolbar_pending: None,
                        custom_agent_labels: None,
                        focused: variant.focused,
                        elapsed_ms: variant.elapsed_ms,
                        terminal_activity_elapsed_ms: variant.elapsed_ms,
                        current_unix_millis: variant.current_unix_millis,
                        detection_evidence: None,
                        project_name: None,
                        project_icon: None,
                        is_project_name_loading: false,
                        titles_loading: &variant.titles_loading,
                        recently_created: &HashMap::new(),
                        terminal_activity: &TerminalActivityTracker::default(),
                        focused_pane_id: variant.focused_pane_id,
                        transitions: &transitions,
                        agent_identifiers: &agent_identifiers,
                        agent_models: &HashMap::new(),
                        icons: &IconSettings::default(),
                        row_layout: &variant.layout,
                        workspace_git_statuses: &workspace_git_statuses,
                        show_worktree_branch_line: variant.branch_line,
                        tree_order: TreeOrder::Manual,
                        show_project_separators: variant.separators,
                        sidebar_density: variant.density,
                        use_stable_glyphs: variant.use_stable_glyphs,
                        agent_monitoring_mode: variant.mode,
                        attention_progress_reports: true,
                        custom_status_rules: None,
                        screen_observations: None,
                        screen_pane_id: None,
                        icon_motion: crate::config::MotionLevel::Full,
                        attention_running_indicator:
                            crate::agent_monitoring::AttentionRunningIndicator::default(),
                        show_inferred_title_icons: false,
                        frozen_panes: &variant.frozen,
                        blocking_errors: None,
                        pane_view: None,
                        cost: None,
                        hover: TreeHoverState {
                            node: variant.hover,
                            ..TreeHoverState::default()
                        },
                        sidebar_files: &Default::default(),
                        chatroom_projects: &HashSet::new(),
                        resources: None,
                        panes: &HashMap::new(),
                    },
                ));
            })
            .unwrap();
        set_compose_all_pane_labels(false);
        (terminal.backend().buffer().clone(), painted.unwrap())
    }

    /// Renders one frame both ways from identical states and asserts the
    /// buffer, the hit rows, the row-layout slots and the scroll agree. The
    /// window-composed state is returned so callers can keep scrolling it.
    fn assert_same_frame(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        variant: &Variant,
        context: &str,
    ) {
        let _guard = ComposeAllGuard;
        let mut full_state = copy_tree_state_for_presentation(state);
        let mut window_state = copy_tree_state_for_presentation(state);
        let (full_buffer, full_rows) = render_variant(tree, &mut full_state, variant, true);
        let (window_buffer, window_rows) = render_variant(tree, &mut window_state, variant, false);
        assert_eq!(window_buffer, full_buffer, "buffer differs: {context}");
        assert_eq!(
            window_rows.rows, full_rows.rows,
            "hit rows differ: {context}"
        );
        assert_eq!(
            window_rows.layout_slots, full_rows.layout_slots,
            "layout slots differ: {context}"
        );
        assert_eq!(
            window_state.get_offset(),
            full_state.get_offset(),
            "scroll differs: {context}"
        );
        // Carry the rendered scroll forward like a live session does.
        *state = window_state;
    }

    fn opened_state(opened: &[Vec<NodeId>]) -> TreeState<NodeId> {
        let mut state = TreeState::default();
        for path in opened {
            state.open(path.clone());
        }
        state
    }

    #[test]
    fn window_composition_matches_full_composition_across_layouts_and_scroll() {
        let (tree, opened, panes) = many_row_tree();
        let deep_pane = panes[20];
        let deep_path = tree_path(&tree, deep_pane);
        for separators in [false, true] {
            for branch_line in [false, true] {
                for density in [SidebarDensity::Compact, SidebarDensity::Comfortable] {
                    for layout in [TreeRowLayout::default(), TreeRowLayout::mixed()] {
                        for height in [5, 11, 24, 60] {
                            for offset in [0, 3, 17, 40] {
                                for select in [false, true] {
                                    let variant = Variant {
                                        area: Rect::new(0, 0, 44, height),
                                        separators,
                                        branch_line,
                                        density,
                                        layout: layout.clone(),
                                        ..Variant::default()
                                    };
                                    let mut state = opened_state(&opened);
                                    state.set_item_offset(offset);
                                    if select {
                                        state.select(deep_path.clone());
                                    }
                                    assert_same_frame(
                                        &tree,
                                        &mut state,
                                        &variant,
                                        &format!(
                                            "separators {separators}, branch {branch_line}, \
                                             density {density:?}, height {height}, \
                                             offset {offset}, select {select}"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn window_composition_follows_every_row_input_change_between_frames() {
        let (mut tree, opened, panes) = many_row_tree();
        let mut state = opened_state(&opened);
        let mut variant = Variant::default();
        let first_visible = panes[0];
        assert_same_frame(&tree, &mut state, &variant, "initial frame");

        // Animation clock only.
        for elapsed_ms in [1_324, 1_684, 2_500, 9_999] {
            variant.elapsed_ms = elapsed_ms;
            assert_same_frame(&tree, &mut state, &variant, "animation frame");
        }
        // Title and status changes on a drawn row.
        tree.rename_node(first_visible, "renamed while drawn", None, None)
            .unwrap();
        assert_same_frame(&tree, &mut state, &variant, "rename");
        tree.set_pane_status(
            first_visible,
            PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
        )
        .unwrap();
        assert_same_frame(&tree, &mut state, &variant, "status change");
        // A drawn row gains a branch line, which changes its height.
        tree.set_pane_workspace(first_visible, Some(workspace("agent/new")))
            .unwrap();
        assert_same_frame(&tree, &mut state, &variant, "branch line added");
        // Selection and scroll.
        state.select(tree_path(&tree, panes[25]));
        assert_same_frame(&tree, &mut state, &variant, "selection below the window");
        state.scroll_up(4);
        assert_same_frame(&tree, &mut state, &variant, "scroll up");
        state.select(tree_path(&tree, panes[2]));
        assert_same_frame(&tree, &mut state, &variant, "selection above the window");
        // Hover, focus, width, density and layout.
        variant.hover = Some(TreeNodeHit {
            id: panes[3],
            row: 4,
            line: 0,
        });
        assert_same_frame(&tree, &mut state, &variant, "hover");
        variant.focused = false;
        assert_same_frame(&tree, &mut state, &variant, "focus lost");
        variant.area = Rect::new(0, 0, 30, 9);
        assert_same_frame(&tree, &mut state, &variant, "narrow and short");
        variant.density = SidebarDensity::Compact;
        variant.layout = TreeRowLayout::all_right();
        assert_same_frame(&tree, &mut state, &variant, "density and layout");
        variant.branch_line = false;
        assert_same_frame(&tree, &mut state, &variant, "branch line setting off");
        // Structure: collapse and reopen a group, add and remove panes.
        state.close(&opened[1]);
        assert_same_frame(&tree, &mut state, &variant, "group collapsed");
        state.open(opened[1].clone());
        assert_same_frame(&tree, &mut state, &variant, "group reopened");
        let added = tree
            .add_pane(
                opened[2][1],
                "added between frames",
                ilium_core::PaneContentKind::Terminal,
            )
            .unwrap();
        state.select(tree_path(&tree, added));
        assert_same_frame(&tree, &mut state, &variant, "pane added and selected");
        tree.remove_node(panes[4]).unwrap();
        assert_same_frame(&tree, &mut state, &variant, "pane removed");
    }

    /// Re-enables (and empties) the pane-row cache even when an assertion
    /// fails, so later tests on this thread start from the default.
    struct RowCacheGuard;
    impl Drop for RowCacheGuard {
        fn drop(&mut self) {
            crate::tree_row_cache::set_row_cache_enabled(true);
        }
    }

    /// Turns every Done agent working, so the Done pulse cannot recompose
    /// rows while a test measures pure animation frames.
    fn without_done_pulses(tree: &mut Tree, panes: &[NodeId]) {
        for pane in panes {
            let is_done = matches!(
                tree.get(*pane).map(|node| &node.kind),
                Some(NodeKind::Pane {
                    status: PaneStatus::Agent(agent),
                    ..
                }) if agent.activity() == AgentActivity::Done
            );
            if is_done {
                tree.set_pane_status(
                    *pane,
                    PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
                )
                .unwrap();
            }
        }
    }

    /// Renders through `assert_same_frame` (cached window against the
    /// uncached full build) and returns the cache counters' change:
    /// (hits, compositions, rejected compositions).
    fn cached_frame(
        tree: &Tree,
        state: &mut TreeState<NodeId>,
        variant: &Variant,
        context: &str,
    ) -> (u64, u64, u64) {
        let (hits, compositions, rejections) = crate::tree_row_cache::row_cache_counters();
        assert_same_frame(tree, state, variant, context);
        let (hits_after, compositions_after, rejections_after) =
            crate::tree_row_cache::row_cache_counters();
        (
            hits_after - hits,
            compositions_after - compositions,
            rejections_after - rejections,
        )
    }

    #[test]
    fn row_cache_patches_only_the_spinner_on_animation_frames() {
        let _guard = RowCacheGuard;
        crate::tree_row_cache::set_row_cache_enabled(true);
        for mode in [
            crate::agent_monitoring::AgentMonitoringMode::Normal,
            crate::agent_monitoring::AgentMonitoringMode::Attention,
            crate::agent_monitoring::AgentMonitoringMode::Custom,
        ] {
            let (mut tree, opened, panes) = many_row_tree();
            without_done_pulses(&mut tree, &panes);
            let mut state = opened_state(&opened);
            let mut variant = Variant {
                mode,
                ..Variant::default()
            };
            let (_, cold, rejected) = cached_frame(&tree, &mut state, &variant, "cold frame");
            assert!(cold > 0, "{mode:?}: the cold frame composes its rows");
            assert_eq!(rejected, 0, "{mode:?}: slot helper disagrees with label");
            assert!(crate::tree_row_cache::row_cache_len() > 0);
            let mut previous = None;
            for step in 1..=12 {
                variant.elapsed_ms += SPINNER_FRAME_MS;
                let (hits, compositions, rejected) =
                    cached_frame(&tree, &mut state, &variant, "animation frame");
                assert_eq!(compositions, 0, "{mode:?}: step {step} recomposed a row");
                assert_eq!(rejected, 0);
                assert!(hits > 0, "{mode:?}: step {step} reused no row");
                let (buffer, _) = render_variant(&tree, &mut state, &variant, false);
                if mode == crate::agent_monitoring::AgentMonitoringMode::Normal {
                    assert_ne!(
                        previous.as_ref(),
                        Some(&buffer),
                        "{mode:?}: the spinner must still move"
                    );
                }
                previous = Some(buffer);
            }
        }
    }

    #[test]
    fn row_cache_recomposes_when_any_row_input_changes() {
        let _guard = RowCacheGuard;
        crate::tree_row_cache::set_row_cache_enabled(true);
        let (mut tree, opened, panes) = many_row_tree();
        without_done_pulses(&mut tree, &panes);
        let mut state = opened_state(&opened);
        let mut variant = Variant::default();
        let drawn = panes[1];
        cached_frame(&tree, &mut state, &variant, "cold frame");

        let mut expect_recomposed = |tree: &Tree, variant: &Variant, context: &str| {
            let (_, compositions, rejected) = cached_frame(tree, &mut state, variant, context);
            assert!(compositions > 0, "{context}: no row was recomposed");
            assert_eq!(rejected, 0, "{context}: slot helper disagrees with label");
        };
        tree.rename_node(drawn, "renamed while cached", None, None)
            .unwrap();
        expect_recomposed(&tree, &variant, "rename");
        tree.set_pane_status(
            drawn,
            PaneStatus::from_activity(AgentClass::Codex, AgentActivity::WaitingApproval, None),
        )
        .unwrap();
        expect_recomposed(&tree, &variant, "status");
        tree.set_node_bookmarked(drawn, true).unwrap();
        expect_recomposed(&tree, &variant, "bookmark");
        let was_unread = tree.get(drawn).unwrap().has_activity_since_focus();
        if was_unread {
            tree.mark_node_focused(drawn).unwrap();
        } else {
            tree.record_node_activity(drawn).unwrap();
        }
        assert_ne!(
            tree.get(drawn).unwrap().has_activity_since_focus(),
            was_unread
        );
        expect_recomposed(&tree, &variant, "unread state");
        variant.focused_pane_id = Some(drawn);
        expect_recomposed(&tree, &variant, "viewed pane");
        variant.frozen.insert(drawn);
        expect_recomposed(&tree, &variant, "frozen");
        variant.titles_loading.insert(drawn);
        expect_recomposed(&tree, &variant, "title inference started");
        variant.elapsed_ms += SPINNER_FRAME_MS;
        expect_recomposed(&tree, &variant, "title inference frame");
        variant.titles_loading.clear();
        expect_recomposed(&tree, &variant, "title inference finished");
        tree.schedule_pane_input(
            drawn,
            ilium_core::ScheduledPaneInput {
                execute_at_unix_millis: 10_000,
                text: "continue".into(),
                send_enter: true,
            },
        )
        .unwrap();
        expect_recomposed(&tree, &variant, "scheduled input");
        variant.current_unix_millis = 2_500;
        expect_recomposed(&tree, &variant, "countdown second");
        tree.set_pane_status(
            drawn,
            PaneStatus::from_activity(AgentClass::Codex, AgentActivity::Done, None),
        )
        .unwrap();
        expect_recomposed(&tree, &variant, "done");
        variant.elapsed_ms += DONE_PULSE_MS;
        expect_recomposed(&tree, &variant, "done pulse");
        variant.use_stable_glyphs = true;
        expect_recomposed(&tree, &variant, "stable glyphs setting");
        variant.mode = crate::agent_monitoring::AgentMonitoringMode::Attention;
        expect_recomposed(&tree, &variant, "attention mode");
        variant.mode = crate::agent_monitoring::AgentMonitoringMode::Custom;
        expect_recomposed(&tree, &variant, "custom mode");
        // Geometry-only changes keep the labels but must still match.
        variant.area = Rect::new(0, 0, 30, 12);
        cached_frame(&tree, &mut state, &variant, "narrow");
        variant.layout = TreeRowLayout::mixed();
        variant.density = SidebarDensity::Comfortable;
        cached_frame(&tree, &mut state, &variant, "layout and density");
        state.scroll_down(6);
        cached_frame(&tree, &mut state, &variant, "scrolled");
    }

    /// Manual microbenchmark: the tree panel on animation-only frames with
    /// the pane-row cache off and on (P07). Each frame advances the clock by
    /// one spinner frame, so every working row's spinner changes, unlike
    /// wall-clock draws that mostly repeat one frame.
    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_tree_render_153_panes_row_cache() {
        let _guard = RowCacheGuard;
        let mut tree = Tree::new();
        let project = tree.add_project(PathBuf::from("/test/benchmark")).unwrap();
        let mut opened = vec![vec![project]];
        let mut groups = Vec::new();
        for group_number in 0..6 {
            let group = tree
                .add_group(project, format!("group {group_number}"))
                .unwrap();
            opened.push(vec![project, group]);
            groups.push(group);
        }
        for pane_number in 0..153 {
            let pane = tree
                .add_pane(
                    groups[pane_number % groups.len()],
                    format!("Agent performance pane {pane_number:03}"),
                    ilium_core::PaneContentKind::Terminal,
                )
                .unwrap();
            tree.set_pane_status(
                pane,
                PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
            )
            .unwrap();
        }
        let mut state = opened_state(&opened);
        let mut variant = Variant {
            area: Rect::new(0, 0, 60, 66),
            ..Variant::default()
        };
        for (enabled, label) in [(false, "uncached"), (true, "row_cache")] {
            crate::tree_row_cache::set_row_cache_enabled(enabled);
            let mut samples = Vec::new();
            for _sample in 0..7 {
                let started = Instant::now();
                for _iteration in 0..200 {
                    variant.elapsed_ms = variant.elapsed_ms.wrapping_add(SPINNER_FRAME_MS);
                    std::hint::black_box(render_variant(&tree, &mut state, &variant, false));
                }
                samples.push(started.elapsed().as_nanos() / 200);
            }
            samples.sort_unstable();
            println!(
                "PERF client.tree_render_153_working_animation_{label} median_ns={} \
                 samples_ns={samples:?}",
                samples[3]
            );
        }
    }

    /// Manual microbenchmark: tree-panel render for 153 working panes in a
    /// 266x68 client, composing every label against the drawn window.
    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_tree_render_153_panes_window_composition() {
        let mut tree = Tree::new();
        let project = tree.add_project(PathBuf::from("/test/benchmark")).unwrap();
        let mut opened = vec![vec![project]];
        let mut groups = Vec::new();
        for group_number in 0..6 {
            let group = tree
                .add_group(project, format!("group {group_number}"))
                .unwrap();
            opened.push(vec![project, group]);
            groups.push(group);
        }
        for pane_number in 0..153 {
            let pane = tree
                .add_pane(
                    groups[pane_number % groups.len()],
                    format!("Agent performance pane {pane_number:03}"),
                    ilium_core::PaneContentKind::Terminal,
                )
                .unwrap();
            tree.set_pane_status(
                pane,
                PaneStatus::from_activity(AgentClass::Claude, AgentActivity::Working, None),
            )
            .unwrap();
        }
        let mut state = opened_state(&opened);
        let mut variant = Variant {
            area: Rect::new(0, 0, 60, 66),
            ..Variant::default()
        };
        for (compose_all, label) in [(true, "all_labels"), (false, "window_labels")] {
            let _guard = ComposeAllGuard;
            let mut samples = Vec::new();
            for _sample in 0..7 {
                let started = Instant::now();
                for _iteration in 0..200 {
                    variant.elapsed_ms = variant.elapsed_ms.wrapping_add(90);
                    std::hint::black_box(render_variant(&tree, &mut state, &variant, compose_all));
                }
                samples.push(started.elapsed().as_nanos() / 200);
            }
            samples.sort_unstable();
            println!(
                "PERF client.tree_render_153_working_{label} median_ns={} samples_ns={samples:?}",
                samples[3]
            );
        }
    }
}
