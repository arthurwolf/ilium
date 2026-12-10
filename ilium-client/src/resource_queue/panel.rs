//! Resource control panel: structured layout, hit map and rendering.
//!
//! `layout` is pure geometry shared by rendering, mouse hit-testing and hover
//! tooltips, so what is drawn is exactly what can be clicked.
use super::{
    detail::{participant_color, segment_spans},
    panel_actions::{ActionGroup, ResourceAction},
    presentation,
    tree::ordered,
};
use crate::app::{App, FocusTarget, RightPanelTarget};
use ilium_core::resource_queue::*;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Sparkline, Table, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;

const NARROW: u16 = 60;
const DAY_MILLIS: i64 = 86_400_000;

fn safe(text: &str) -> String {
    super::terminal_text(text)
}

fn timestamp(millis: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis)
        .map_or("unknown".into(), |time| {
            time.format("%Y-%m-%d %H:%M:%S UTC").to_string()
        })
}

#[derive(Debug, Clone)]
pub(super) struct Button {
    pub action: ResourceAction,
    pub rect: Rect,
    pub enabled: Result<(), String>,
}

/// Breathing room the panel adds around and between its sections. It is
/// derived from the space the panel actually has (CSS-flex style): a small
/// panel gets none and keeps the dense layout, and a larger one grows its
/// side margins, top margin and section gaps as room allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Breathing {
    /// Columns kept clear on the left and right of the panel content.
    pub side: u16,
    /// Rows kept clear above the header.
    pub top: u16,
    /// Rows between sections, and columns between the status cards.
    pub gap: u16,
}

impl Breathing {
    /// Picks the breathing room for a panel whose inside is `inner`. Side
    /// margin grows by one column per 16 columns above the narrow threshold,
    /// capped at four; vertical room is only spent once the panel is tall.
    pub fn for_inner(inner: Rect) -> Self {
        Self {
            side: (inner.width.saturating_sub(NARROW) / 16).min(4),
            top: u16::from(inner.height >= 44),
            gap: u16::from(inner.height >= 34),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct PanelLayout {
    #[cfg(test)]
    pub breathing: Breathing,
    pub header: Rect,
    pub warning: Option<Rect>,
    pub summary: Rect,
    pub queue: Rect,
    pub first_visible: usize,
    pub trend: Option<Rect>,
    pub detail: Rect,
    pub message: Option<Rect>,
    pub captions: Vec<(Rect, &'static str)>,
    pub buttons: Vec<Button>,
}

impl PanelLayout {
    /// Rectangle of the `index`-th queue table row (after bar and header).
    pub fn queue_row(&self, index: usize) -> Option<Rect> {
        let index = index.checked_sub(self.first_visible)?;
        let inner = queue_block().inner(self.queue);
        let y = inner
            .y
            .checked_add(2)?
            .checked_add(u16::try_from(index).ok()?)?;
        (y < inner.bottom()).then(|| Rect::new(inner.x, y, inner.width, 1))
    }
    pub fn button_at(&self, column: u16, row: u16) -> Option<&Button> {
        let point = ratatui::layout::Position::new(column, row);
        self.buttons
            .iter()
            .find(|button| button.rect.contains(point))
    }
}

fn button_text(action: ResourceAction, record: &ResourceRecord) -> String {
    format!("[{}]", action.label(record))
}

/// Flows every group of buttons into rows of `width` cells starting at
/// `origin`, returning captions, buttons and the number of rows used.
fn flow(
    app: &App,
    record: &ResourceRecord,
    origin: Rect,
    aligned: bool,
) -> (Vec<(Rect, &'static str)>, Vec<Button>, u16) {
    let mut captions = Vec::new();
    let mut buttons = Vec::new();
    let (mut x, mut y) = (origin.x, origin.y);
    let right = origin.right();
    for group in [
        ActionGroup::Resource,
        ActionGroup::Queue,
        ActionGroup::Recovery,
        ActionGroup::Remove,
    ] {
        let caption = group.caption();
        let caption_width = if aligned {
            11
        } else {
            u16::try_from(caption.width() + 1).unwrap_or(u16::MAX)
        };
        let members: Vec<_> = ResourceAction::ALL
            .into_iter()
            .filter(|action| action.group() == group)
            .collect();
        let first_width = members
            .first()
            .map_or(0, |action| button_text(*action, record).width() as u16);
        if x > origin.x && (aligned || x.saturating_add(caption_width + first_width) > right) {
            x = origin.x;
            y = y.saturating_add(1);
        }
        if y < origin.bottom() {
            captions.push((Rect::new(x, y, caption_width.min(right - x), 1), caption));
        }
        x = x.saturating_add(caption_width);
        for action in members {
            let text = button_text(action, record);
            let width = u16::try_from(text.width())
                .unwrap_or(u16::MAX)
                .min(origin.width);
            if x > origin.x && x.saturating_add(width) > right {
                x = origin.x + if aligned { caption_width } else { 0 };
                y = y.saturating_add(1);
            }
            if y < origin.bottom() {
                buttons.push(Button {
                    action,
                    rect: Rect::new(x, y, width, 1),
                    enabled: action.availability(app, record),
                });
            }
            x = x.saturating_add(width + 1);
        }
        x = x.saturating_add(1);
    }
    (captions, buttons, y.saturating_sub(origin.y) + 1)
}

fn projection(app: &App, record: &ResourceRecord) -> presentation::QueuePresentation {
    presentation::project(
        record,
        app.resources.clock_now().as_ref(),
        app.resources.observation_error.as_deref(),
    )
}

pub(super) fn layout(app: &App, record: &ResourceRecord, area: Rect) -> PanelLayout {
    let presentation = projection(app, record);
    let warning = warning_text(app, record, &presentation);
    panel_layout(app, record, area, &ordered(record), warning.is_some())
}

fn panel_layout(
    app: &App,
    record: &ResourceRecord,
    area: Rect,
    entries: &[&Reservation],
    has_warning: bool,
) -> PanelLayout {
    let inner = Block::bordered().inner(area);
    let breathing = Breathing::for_inner(inner);
    let body = Rect {
        x: inner.x.saturating_add(breathing.side),
        y: inner.y.saturating_add(breathing.top),
        width: inner.width.saturating_sub(breathing.side * 2),
        height: inner.height.saturating_sub(breathing.top),
    };
    let aligned = body.width >= 76 && body.height >= 28;
    let (_, _, rows) = flow(
        app,
        record,
        Rect::new(body.x, body.y, body.width, u16::MAX / 2),
        aligned,
    );
    let queue_len = entries.len();
    let queue_height = if queue_len == 0 {
        0
    } else {
        4 + u16::try_from(queue_len.min(6)).unwrap_or(6)
    };
    let show_trend = inner.height >= 34
        && body.width >= NARROW
        && record
            .reservations
            .iter()
            .any(|claim| claim.acquired_at.is_some() && claim.terminal_at.is_some());
    let has_message = app.resources.error.is_some() || app.resources.pending.is_some();
    let gap = breathing.gap;
    // Spacer rows are zero-length when the gap is off or the section below is
    // hidden, so a compact panel keeps exactly the dense layout.
    let [header, warning, _, summary, _, queue, _, trend, detail, _, message, _, buttons] =
        Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(u16::from(has_warning)),
            Constraint::Length(gap),
            Constraint::Length(1),
            Constraint::Length(gap),
            Constraint::Length(queue_height),
            Constraint::Length(if show_trend { gap } else { 0 }),
            Constraint::Length(if show_trend { 3 } else { 0 }),
            Constraint::Fill(1),
            Constraint::Length(if has_message { gap } else { 0 }),
            Constraint::Length(u16::from(has_message)),
            Constraint::Length(gap),
            Constraint::Length(rows),
        ])
        .areas(body);
    let (captions, flowed, _) = flow(app, record, buttons, aligned);
    let capacity = usize::from(queue_block().inner(queue).height.saturating_sub(2));
    let selected = app
        .resources
        .selected_reservation
        .as_ref()
        .and_then(|id| entries.iter().position(|claim| &claim.id == id))
        .unwrap_or(0);
    let first_visible = (selected + 1).saturating_sub(capacity.max(1));
    PanelLayout {
        first_visible,
        #[cfg(test)]
        breathing,
        header,
        warning: has_warning.then_some(warning),
        summary,
        queue,
        trend: show_trend.then_some(trend),
        detail,
        message: has_message.then_some(message),
        captions,
        buttons: flowed,
    }
}

fn warning_text(
    app: &App,
    record: &ResourceRecord,
    presentation: &presentation::QueuePresentation,
) -> Option<String> {
    let debt = app.resources.catalog.as_ref().is_some_and(|catalog| {
        catalog
            .links
            .iter()
            .any(|link| link.resource_id == record.definition.id && link.sync_debt.is_some())
    });
    if let Some(error) = app.resources.visible_observation_error() {
        Some(format!(
            "⚠ Observation failed · ETA unknown · {}",
            safe(error)
        ))
    } else if record.clearance_required {
        Some(
            "⚠ Physical clearance required · press [Confirm safe] once the hardware is safe".into(),
        )
    } else if app.resources.observation_error.is_some() {
        None
    } else if let Some(reason) = presentation.uncertainty.as_ref() {
        Some(format!("⚠ ETA unknown · {}", safe(reason)))
    } else if debt {
        Some("⚠ Instruction sync needs repair · press [Repair setup]".into())
    } else {
        None
    }
}

fn elapsed_seconds(app: &App, reservation: &Reservation) -> Option<u64> {
    let clock = app.resources.clock_now()?;
    let acquired = reservation.acquired_at.as_ref()?;
    (clock.boot_id == acquired.boot_id)
        .then(|| {
            clock
                .monotonic_millis
                .checked_sub(acquired.monotonic_millis)
        })
        .flatten()
        .map(|millis| millis / 1000)
}

fn busy_ratio(record: &ResourceRecord, now: i64) -> f64 {
    let start = now - DAY_MILLIS;
    let busy: i64 = record
        .reservations
        .iter()
        .filter_map(|claim| {
            let acquired = claim.acquired_at.as_ref()?.unix_millis;
            let end = claim.terminal_at.unwrap_or(now).min(now);
            let begin = acquired.max(start);
            (end > begin).then_some(end - begin)
        })
        .sum();
    (busy as f64 / DAY_MILLIS as f64).clamp(0.0, 1.0)
}

fn hold_seconds(app: &App, record: &ResourceRecord) -> Vec<u64> {
    let mut finished: Vec<_> = record
        .reservations
        .iter()
        .filter_map(|claim| {
            let acquired = claim.acquired_at.as_ref()?.unix_millis;
            let end = claim.terminal_at?;
            Some((end, u64::try_from((end - acquired).max(0) / 1000).ok()?))
        })
        .collect();
    finished.sort_by_key(|(end, _)| *end);
    let mut seconds: Vec<u64> = finished.into_iter().map(|(_, hold)| hold).collect();
    if let Some(owner) = record
        .reservations
        .iter()
        .find(|claim| claim.state.occupied())
    {
        seconds.push(elapsed_seconds(app, owner).unwrap_or(0));
    }
    seconds
}

fn plain_kind(kind: &ResourceLifecycleKind) -> &'static str {
    match kind {
        ResourceLifecycleKind::Created => "Created",
        ResourceLifecycleKind::Linked => "Added to a project",
        ResourceLifecycleKind::Unlinked => "Removed from a project",
        ResourceLifecycleKind::Edited => "Edited",
        ResourceLifecycleKind::Archived => "Deleted",
        ResourceLifecycleKind::Reserved => "Joined the queue",
        ResourceLifecycleKind::Acquired => "Took the hardware",
        ResourceLifecycleKind::Released => "Gave the hardware back",
        ResourceLifecycleKind::Cancelled => "Left the queue",
        ResourceLifecycleKind::Revoked => "Ownership taken back",
        ResourceLifecycleKind::NeedsAttention => "Needs attention",
        ResourceLifecycleKind::GateChanged => "Queue paused, resumed or offline",
        ResourceLifecycleKind::RecoveryConfirmed => "Hardware confirmed safe",
        ResourceLifecycleKind::EstimateChanged => "Time estimate changed",
        ResourceLifecycleKind::Acknowledged => "Acknowledged",
        ResourceLifecycleKind::ProjectRebound => "Project moved",
        ResourceLifecycleKind::BootFenced => "Cleared after a restart",
    }
}

fn kind_color(kind: &ResourceLifecycleKind) -> Color {
    match kind {
        ResourceLifecycleKind::Revoked
        | ResourceLifecycleKind::NeedsAttention
        | ResourceLifecycleKind::BootFenced
        | ResourceLifecycleKind::Archived => crate::theme::status_tones().warning,
        ResourceLifecycleKind::Acquired | ResourceLifecycleKind::RecoveryConfirmed => {
            crate::theme::status_tones().success
        }
        ResourceLifecycleKind::Reserved | ResourceLifecycleKind::GateChanged => {
            crate::theme::status_tones().info
        }
        _ => Color::Gray,
    }
}

fn heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_owned(),
        Style::default()
            .fg(crate::theme::status_tones().info)
            .add_modifier(Modifier::BOLD),
    ))
}

/// `label ……… value`, with grey dotted leaders when there is room.
fn row(label: &str, value: String, width: u16) -> Line<'static> {
    let gap = usize::from(width).saturating_sub(label.width() + value.width());
    if gap < 5 {
        return Line::from(format!("{label}: {value}"));
    }
    Line::from(vec![
        Span::styled(label.to_owned(), Style::default()),
        crate::value_control::leader_span(gap),
        Span::raw(value),
    ])
}

fn detail_lines(
    app: &App,
    record: &ResourceRecord,
    inner: Rect,
    queue: &[&Reservation],
    presentation: &presentation::QueuePresentation,
) -> Vec<Line<'static>> {
    let width = inner.width;
    // Each logical line occupies at least one row. Skip formatting the
    // unobservable tail, which can contain thousands of historical fields.
    let limit = usize::from(app.resources.scroll) + usize::from(inner.height);
    let definition = &record.definition;
    let revision = app
        .resources
        .catalog
        .as_ref()
        .map_or(0, |catalog| catalog.revision);
    let mut lines = Vec::new();
    match &record.gate {
        ResourceGate::Open => {}
        ResourceGate::Paused { reason } | ResourceGate::Unavailable { reason } => {
            lines.push(Line::from(Span::styled(
                safe(reason),
                Style::default().fg(crate::theme::status_tones().warning),
            )));
        }
    }
    if !definition.rules.trim().is_empty() {
        lines.push(heading("Usage rules"));
        lines.push(Line::from(safe(&definition.rules)));
        lines.push(Line::default());
    }
    if !queue.is_empty() {
        lines.push(heading("Request details"));
    }
    let estimates: std::collections::HashMap<_, _> = presentation
        .snapshot
        .iter()
        .flat_map(|snapshot| &snapshot.queue)
        .map(|entry| (&entry.reservation.id, &entry.estimate))
        .collect();
    // Keep the selected request at the start of the scrollable details.
    let selected = app.resources.selected_reservation.as_ref();
    let focused = queue.iter().filter(|claim| Some(&claim.id) == selected);
    let remaining = queue.iter().filter(|claim| Some(&claim.id) != selected);
    for reservation in focused.chain(remaining) {
        if lines.len() >= limit {
            return lines;
        }
        let entry = estimates.get(&reservation.id);
        let elapsed = elapsed_seconds(app, reservation).map_or("unknown".into(), duration_label);
        let start = entry
            .and_then(|estimate| estimate.estimated_start_unix_millis)
            .or_else(|| {
                reservation
                    .acquired_at
                    .as_ref()
                    .map(|clock| clock.unix_millis)
            });
        lines.push(Line::from(Span::styled(
            format!(
                "{} {} · {} estimate",
                if app.resources.selected_reservation.as_ref() == Some(&reservation.id) {
                    "▸"
                } else {
                    " "
                },
                safe(&reservation.agent.label),
                duration_label(reservation.estimate_seconds)
            ),
            Style::default().fg(participant_color(&reservation.id)),
        )));
        let timing = if let Some(acquired) = reservation.acquired_at.as_ref() {
            format!(
                "In use since {} · elapsed {elapsed}",
                timestamp(acquired.unix_millis)
            )
        } else {
            format!(
                "Requested {} · estimated start {}",
                timestamp(reservation.requested_at.unix_millis),
                start.map_or("unknown".into(), timestamp)
            )
        };
        lines.push(Line::from(Span::styled(
            format!("  {timing}"),
            Style::default(),
        )));
        if reservation.acquisition_pending {
            lines.push(Line::from("  Handoff pending"));
        }
        if let ReservationState::NeedsAttention { reason } = &reservation.state {
            lines.push(Line::from(Span::styled(
                format!("  {}", safe(reason)),
                Style::default().fg(crate::theme::status_tones().warning),
            )));
            let status = ilium_core::resource_queue::describe_custody(record, reservation);
            if let Some(missing) = status.missing_evidence {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  Still occupying: {missing}. Next: {}",
                        status.available_action.replace('_', " ")
                    ),
                    Style::default().fg(Color::Yellow),
                )));
            }
        }
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    lines.push(heading("About this resource"));
    if !definition.description.trim().is_empty() {
        lines.push(Line::from(safe(&definition.description)));
    }
    lines.push(Line::from(
        "One owner at a time, in request order. Estimates never release hardware.",
    ));
    lines.push(Line::default());
    lines.push(heading("Linked projects"));
    let mut any_link = false;
    if let Some(catalog) = &app.resources.catalog {
        for link in catalog
            .links
            .iter()
            .filter(|link| link.resource_id == definition.id)
        {
            any_link = true;
            lines.push(row(
                &safe(&link.project_path),
                format!(
                    "slug {} · since {}",
                    safe(&link.slug),
                    timestamp(link.created_at_unix_millis)
                ),
                width,
            ));
            if let Some(debt) = &link.sync_debt {
                lines.push(Line::from(Span::styled(
                    format!("  Instruction/settings sync pending: {}", safe(debt)),
                    Style::default().fg(crate::theme::status_tones().warning),
                )));
            }
        }
    }
    if !any_link {
        lines.push(Line::from("No project uses this resource."));
    }
    lines.push(Line::default());
    lines.push(heading("Recent activity"));
    let mut events = 0;
    if let Some(catalog) = &app.resources.catalog {
        for event in catalog
            .history
            .iter()
            .filter(|event| event.resource_id == definition.id)
            .rev()
            .take(32)
        {
            events += 1;
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", timestamp(event.unix_millis)),
                    Style::default().fg(crate::theme::status_tones().muted),
                ),
                Span::styled(
                    format!("{} ", plain_kind(&event.kind)),
                    Style::default()
                        .fg(kind_color(&event.kind))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "· revision {}.{} · {}",
                    event.revision,
                    event.ordinal,
                    safe(&event.message)
                )),
            ]));
        }
    }
    if events == 0 {
        lines.push(Line::from("Nothing has happened yet."));
    }
    let mut finished: Vec<_> = record
        .reservations
        .iter()
        .filter(|reservation| !reservation.state.active())
        .collect();
    finished.sort_by_key(|reservation| std::cmp::Reverse(reservation.terminal_at));
    if !finished.is_empty() {
        lines.push(Line::default());
        lines.push(heading("Finished requests (latest 16)"));
        for reservation in finished.into_iter().take(16) {
            lines.push(Line::from(format!(
                "{} · {} · {:?} · ended {}",
                reservation.id,
                safe(&reservation.agent.label),
                reservation.state,
                reservation.terminal_at.map_or("unknown".into(), timestamp)
            )));
        }
    }
    lines.push(Line::default());
    lines.push(heading("Technical details"));
    lines.push(row("Resource", definition.id.to_string(), width));
    lines.push(row("Kind", safe(&definition.kind), width));
    lines.push(row(
        "Hardware identity",
        definition
            .physical_identity
            .as_deref()
            .map(safe)
            .unwrap_or("Unspecified — identity is user managed".into()),
        width,
    ));
    lines.push(row("Catalog revision", revision.to_string(), width));
    lines.push(row(
        "Created",
        timestamp(definition.created_at_unix_millis),
        width,
    ));
    lines.push(row(
        "Updated",
        timestamp(definition.updated_at_unix_millis),
        width,
    ));
    let attached: std::collections::HashSet<_> = app.resources.waits.values().collect();
    for reservation in queue {
        if lines.len() >= limit {
            break;
        }
        lines.push(Line::default());
        lines.push(heading(&safe(&reservation.agent.label)));
        lines.push(row("Request", reservation.id.to_string(), width));
        lines.push(row(
            "Requested",
            timestamp(reservation.requested_at.unix_millis),
            width,
        ));
        lines.push(row(
            "Project",
            reservation.agent.project_id.to_string(),
            width,
        ));
        lines.push(row("Pane", reservation.agent.pane_id.0.to_string(), width));
        lines.push(row(
            "Generation",
            reservation.ownership_generation.to_string(),
            width,
        ));
        lines.push(row("Session", safe(&reservation.agent.session_id), width));
        lines.push(row(
            "Runtime",
            safe(&reservation.agent.runtime_generation),
            width,
        ));
        lines.push(row(
            "Invocation",
            reservation.agent.invocation_id.to_string(),
            width,
        ));
        lines.push(row(
            "Local wait attached",
            if attached.contains(&reservation.id) {
                "Yes"
            } else {
                "No"
            }
            .into(),
            width,
        ));
    }
    lines
}

fn queue_state_text(
    app: &App,
    reservation: &Reservation,
    snapshot: Option<&ResourceQueueSnapshot>,
) -> (String, String) {
    if matches!(reservation.state, ReservationState::NeedsAttention { .. }) {
        return ("Needs attention".into(), "—".into());
    }
    if reservation.state.occupied() {
        let held = elapsed_seconds(app, reservation).map_or("held ?".into(), |seconds| {
            format!("held {}", duration_label(seconds))
        });
        return ("Using now".into(), held);
    }
    let entry = snapshot.and_then(|snapshot| {
        snapshot
            .queue
            .iter()
            .find(|entry| entry.reservation.id == reservation.id)
    });
    match entry {
        Some(entry) => (
            format!("Waiting · queue {}", entry.position),
            entry
                .estimate
                .wait_seconds
                .map_or("ETA unknown".into(), |seconds| {
                    format!("~{}", duration_label(seconds))
                }),
        ),
        None => ("Waiting".into(), "ETA unknown".into()),
    }
}

pub fn render(app: &App, frame: &mut Frame, area: Rect) {
    let RightPanelTarget::Resource {
        ref resource_id, ..
    } = app.right_panel_target
    else {
        return;
    };
    let Some(record) = app.resources.record(resource_id) else {
        frame.render_widget(
            Paragraph::new("Resource state unavailable; reconnect to refresh")
                .block(crate::theme::block(true).title("Shared resource")),
            area,
        );
        return;
    };
    let focused = app.focus == FocusTarget::Pane;
    frame.render_widget(
        crate::theme::block(focused).title("Resource control panel"),
        area,
    );
    let queue = ordered(record);
    let presentation = projection(app, record);
    let warning = warning_text(app, record, &presentation);
    let panel = panel_layout(app, record, area, &queue, warning.is_some());
    render_header(app, frame, record, &panel);
    if let Some(rect) = panel.warning {
        if let Some(text) = warning {
            frame.render_widget(
                Paragraph::new(text)
                    .style(Style::default().fg(crate::theme::status_tones().warning)),
                rect,
            );
        }
    }
    render_summary(app, frame, record, &panel);
    render_queue(app, frame, &queue, &presentation, &panel);
    if let Some(rect) = panel.trend {
        render_trend(app, frame, record, rect);
    }
    if panel.detail.height > 1 && panel.detail.width > 0 {
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(crate::theme::status_tones().muted))
            .title(" Details · scroll for history ");
        let inner = block.inner(panel.detail);
        let lines = detail_lines(app, record, inner, &queue, &presentation);
        let paragraph = Paragraph::new(super::sanitized_lines(lines)).wrap(Wrap { trim: false });
        // Counting source lines cut off the end of wrapped descriptions.
        let scroll = if app.resources.scroll == 0 {
            0
        } else {
            let rows = paragraph.line_count(inner.width.max(1));
            app.resources.scroll.min(
                u16::try_from(rows.saturating_sub(usize::from(inner.height))).unwrap_or(u16::MAX),
            )
        };
        frame.render_widget(block, panel.detail);
        frame.render_widget(paragraph.scroll((scroll, 0)), inner);
    }
    if let Some(rect) = panel.message {
        let (text, color) = if let Some(error) = &app.resources.error {
            (safe(error), Color::Red)
        } else {
            (
                "Saving / loading authoritative resource state…".into(),
                crate::theme::status_tones().muted,
            )
        };
        frame.render_widget(Paragraph::new(text).style(Style::default().fg(color)), rect);
    }
    for (rect, caption) in &panel.captions {
        frame.render_widget(
            Paragraph::new(format!("{caption} ")).style(
                Style::default()
                    .fg(crate::theme::status_tones().muted)
                    .add_modifier(Modifier::BOLD),
            ),
            *rect,
        );
    }
    for button in &panel.buttons {
        let hovered = app
            .resources
            .hovered_action
            .is_some_and(|(action, _)| action == button.action);
        let style = if button.enabled.is_err() {
            Style::default().fg(crate::theme::status_tones().muted)
        } else if matches!(
            button.action,
            ResourceAction::Delete | ResourceAction::TakeBack
        ) {
            Style::default().fg(crate::theme::status_tones().danger)
        } else {
            Style::default().fg(crate::theme::status_tones().info)
        };
        let style = if hovered {
            style.add_modifier(Modifier::REVERSED)
        } else {
            style
        };
        frame.render_widget(
            Paragraph::new(button_text(button.action, record)).style(style),
            button.rect,
        );
    }
}

fn render_header(app: &App, frame: &mut Frame, record: &ResourceRecord, panel: &PanelLayout) {
    let (state, color) = super::tree::availability(
        record,
        &app.ui_settings.icons,
        app.ui_settings.use_stable_glyphs,
        app.resources.visible_observation_error().is_some(),
    );
    let title = crate::tree_ui::elide_middle(
        &safe(&record.definition.title),
        usize::from(panel.header.width).saturating_sub(state.width() + 2),
    );
    let mut subtitle = if title.is_empty() {
        safe(&record.definition.title)
    } else {
        safe(&record.definition.kind)
    };
    if let Some(identity) = &record.definition.physical_identity {
        subtitle.push_str(" · ");
        subtitle.push_str(&safe(identity));
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    state,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
            ]),
            Line::from(Span::styled(subtitle, Style::default())),
        ]),
        panel.header,
    );
}

fn duration_label(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

fn render_summary(app: &App, frame: &mut Frame, record: &ResourceRecord, panel: &PanelLayout) {
    if app.resources.visible_observation_error().is_some() {
        frame.render_widget(Paragraph::new("Last known details below"), panel.summary);
        return;
    }
    let owner = record.reservations.iter().find(|c| c.state.occupied());
    let waiting = record
        .reservations
        .iter()
        .filter(|c| matches!(c.state, ReservationState::Queued))
        .count();
    let owner_text = owner.map_or_else(
        || "No owner".to_owned(),
        |claim| {
            let held = elapsed_seconds(app, claim)
                .map_or(String::new(), |s| format!(" · {}", duration_label(s)));
            format!("Held by {}{held}", safe(&claim.agent.label))
        },
    );
    let usage = app.resources.clock_now().map_or_else(String::new, |clock| {
        format!(
            "   {:.0}% busy in 24 h",
            100.0 * busy_ratio(record, clock.unix_millis)
        )
    });
    let mut summary = format!("   {waiting} waiting");
    let width = usize::from(panel.summary.width);
    if owner_text.width() + summary.width() + usage.width() <= width {
        summary.push_str(&usage);
    }
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(crate::tree_ui::elide_middle(
                &owner_text,
                width.saturating_sub(summary.width()),
            )),
            Span::styled(summary, Style::default()),
        ])),
        panel.summary,
    );
}

fn queue_block() -> Block<'static> {
    Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(crate::theme::status_tones().muted))
        .title(" Queue · first in, first out ")
}

fn render_queue(
    app: &App,
    frame: &mut Frame,
    queue: &[&Reservation],
    presentation: &presentation::QueuePresentation,
    panel: &PanelLayout,
) {
    if panel.queue.height == 0 {
        return;
    }
    let block = queue_block();
    let inner = block.inner(panel.queue);
    frame.render_widget(block, panel.queue);
    let selected = app
        .resources
        .selected_reservation
        .as_ref()
        .and_then(|id| queue.iter().position(|claim| &claim.id == id));
    if inner.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::from(segment_spans(
            queue,
            presentation,
            selected,
            inner.width,
        ))),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height < 2 {
        return;
    }
    let narrow = inner.width < NARROW;
    let header = Row::new(if narrow {
        vec!["#", "Agent", "State"]
    } else {
        vec!["#", "Agent", "State", "Estimate", "Time"]
    })
    .style(Style::default().add_modifier(Modifier::BOLD));
    let rows = queue
        .iter()
        .enumerate()
        .skip(panel.first_visible)
        .take(usize::from(inner.height.saturating_sub(2)))
        .map(|(index, claim)| {
            let (state, time) = queue_state_text(app, claim, presentation.snapshot.as_ref());
            let color = participant_color(&claim.id);
            let mut cells = vec![
                Cell::from(Span::styled(
                    format!("{}", index + 1),
                    Style::default().fg(color),
                )),
                Cell::from(safe(&claim.agent.label)),
                Cell::from(state),
            ];
            if !narrow {
                cells.push(Cell::from(duration_label(claim.estimate_seconds)));
                cells.push(Cell::from(time));
            }
            let row = Row::new(cells);
            if Some(index) == selected {
                row.style(Style::default().add_modifier(Modifier::REVERSED))
            } else {
                row
            }
        });
    let widths: Vec<Constraint> = if narrow {
        vec![
            Constraint::Length(3),
            Constraint::Fill(1),
            Constraint::Length(16),
        ]
    } else {
        vec![
            Constraint::Length(3),
            Constraint::Fill(1),
            Constraint::Length(18),
            Constraint::Length(9),
            Constraint::Length(14),
        ]
    };
    frame.render_widget(
        Table::new(rows, widths).header(header),
        Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1),
    );
}

fn render_trend(app: &App, frame: &mut Frame, record: &ResourceRecord, rect: Rect) {
    let data = hold_seconds(app, record);
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(crate::theme::status_tones().muted))
        .title(" Hold times · oldest to newest ");
    if data.is_empty() {
        frame.render_widget(
            Paragraph::new("No finished use yet — the graph fills as agents release the hardware.")
                .block(block),
            rect,
        );
        return;
    }
    // Keep the most recent measurements when the history exceeds the graph.
    let data = &data[data.len().saturating_sub(usize::from(rect.width))..];
    let max = data.iter().copied().max().unwrap_or(0);
    frame.render_widget(
        Sparkline::default()
            .data(data)
            .style(Style::default().fg(crate::theme::status_tones().info))
            .block(block.title_bottom(format!(
                " peak {} · {} uses ",
                duration_label(max),
                data.len()
            ))),
        rect,
    );
}
