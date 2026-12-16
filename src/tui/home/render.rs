//! Rendering for HomeView

use crate::time::Timestamp;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use std::time::{Duration, Instant};

use rattles::presets::prelude as spinners;

use super::bindings::ActionId;
use super::update_bar::UpdateBar;
use super::ConfirmationToken;
use super::{
    get_indent, live_send, DragKind, HomeView, TerminalMode, ViewMode, ICON_ARCHIVED_SECTION,
    ICON_COLLAPSED, ICON_DELETING, ICON_DORMANT, ICON_ERROR, ICON_EXPANDED, ICON_IDLE, ICON_PINNED,
    ICON_STOPPED, ICON_SUGGESTED, ICON_TERMINAL, ICON_TRASH_SECTION, ICON_UNKNOWN, ICON_UNREAD,
};
use crate::session::config::{GroupByMode, NarrowLayout, RowTagMode, SidebarPosition, SortOrder};
use crate::session::{Item, Status};
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::components::preview::{self, CachedPreview};
use crate::tui::components::{
    format_scroll_indicator, prefix_within_width, rendered_width,
    set_prefixed_input_cursor_position, truncate_to_width, HelpOverlay, Preview,
};
use crate::tui::responsive;
use crate::tui::styles::{has_min_contrast, Theme};

/// Derive a frame offset from a session's creation timestamp so that
/// sessions started at different times show visually distinct spinner positions.
fn session_offset(created_at: &Timestamp) -> usize {
    created_at.as_millis() as usize
}

/// Build the list-pane title. `prefix` is the leading label ("aoe", "Terminals",
/// "Tool: <name>"); `profile` is `Some(name)` only when a real filter is active, so the
/// default all-profiles state drops the `[<profile>]` segment. Group and sort state hang
/// off the prefix as `· groups` / `· name`, each dropped when it is the default, unless a
/// web plugin sort applies, which names the sort this view keeps.
fn compose_list_title(
    prefix: &str,
    profile: Option<&str>,
    group_by: GroupByMode,
    sort_order: SortOrder,
    web_plugin_sort: bool,
) -> String {
    let mut suffix = String::new();
    if group_by != GroupByMode::default() {
        suffix.push_str(" · ");
        suffix.push_str(&group_by.label().to_lowercase());
    }
    if sort_order != SortOrder::default() || web_plugin_sort {
        suffix.push_str(" · ");
        suffix.push_str(&sort_order.label().to_lowercase());
    }
    if web_plugin_sort {
        suffix.push_str(" (plugin sort on web)");
    }
    let profile_tag = match profile {
        Some(name) => format!(" [{}]", name),
        None => String::new(),
    };
    format!(" {}{}{} ", prefix, profile_tag, suffix)
}

/// Pane arrangement used to keep one shared separator between list and preview.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ListLayout {
    Horizontal(SidebarPosition),
    Stacked,
    /// The list owns the whole content area, so it closes every border.
    Full,
}

impl ListLayout {
    /// The preview owns the shared separator; omit the adjacent list border.
    fn list_borders(self) -> Borders {
        match self {
            Self::Full => Borders::ALL,
            Self::Stacked => Borders::TOP | Borders::LEFT | Borders::RIGHT,
            Self::Horizontal(SidebarPosition::Left) => {
                Borders::TOP | Borders::LEFT | Borders::BOTTOM
            }
            Self::Horizontal(SidebarPosition::Right) => {
                Borders::TOP | Borders::RIGHT | Borders::BOTTOM
            }
        }
    }
}

/// Return `(list, preview)` rectangles in logical order for either screen position.
fn sidebar_areas(
    area: Rect,
    list_width: u16,
    preview_min: u16,
    position: SidebarPosition,
) -> (Rect, Rect) {
    let list = Constraint::Length(list_width);
    let preview = Constraint::Min(preview_min);
    let constraints = match position {
        SidebarPosition::Left => [list, preview],
        SidebarPosition::Right => [preview, list],
    };
    let chunks = Layout::horizontal(constraints).split(area);
    match position {
        SidebarPosition::Left => (chunks[0], chunks[1]),
        SidebarPosition::Right => (chunks[1], chunks[0]),
    }
}

/// Extra rows captured beyond the visible window so moderate scrolls don't force a fresh
/// capture on every wheel tick. Cache invalidation uses the same reserve.
const CAPTURE_BUFFER: u16 = 20;

/// Rows the compact system-health strip occupies.
const DIAGNOSTICS_STRIP_HEIGHT: u16 = 1;

const LIVE_SEND_RESIZE_RETRY_DELAY: Duration = Duration::from_secs(1);

fn live_resize_retry_due(
    retry_at: &mut Option<Instant>,
    resize_failed: bool,
    now: Instant,
) -> bool {
    if resize_failed {
        *retry_at = Some(now + LIVE_SEND_RESIZE_RETRY_DELAY);
    }
    if retry_at.is_some_and(|deadline| deadline <= now) {
        *retry_at = None;
        true
    } else {
        false
    }
}

/// Window captured while the user is off the live edge: the full scrollback in one shot,
/// rather than a window that re-anchors to the advancing live edge on every capture.
/// Matches tmux's default `history-limit` and the VT grid's `SCROLLBACK_LINES`.
const READING_CAPTURE_LINES: u16 = 2000;

/// Map a tmux pane cursor onto the preview's output rect for live-send.
///
/// `cursor.x`/`y` are pane relative; on a composite, add the pane origin from
/// [`crate::tmux::PaneCursor::composite_pane0`]. The renderer bottom-anchors captures that
/// overflow `output`, so the row is `output.y + min(line_count, visible_rows) -
/// pane_height + top + cursor.y`, while a short capture anchors at the top. That keeps the
/// cursor on the same text row for the status-row offset (#3515) and the shorter-pane case
/// (#2742). A hidden or out-of-bounds cursor yields `None`.
pub(super) fn map_live_preview_cursor(
    output: Rect,
    visible_rows: usize,
    line_count: usize,
    cursor: crate::tmux::PaneCursor,
) -> Option<Position> {
    if !cursor.visible {
        return None;
    }
    let anchor = line_count.min(visible_rows) as i32;
    let (left, top) = cursor
        .composite_pane0
        .map_or((0, 0), |rect| (rect.left as i32, rect.top as i32));
    let row = output.y as i32 + (anchor - cursor.pane_height as i32) + top + cursor.y as i32;
    let col = output.x as i32 + left + cursor.x as i32;
    if row < output.y as i32
        || row >= output.y as i32 + output.height as i32
        || col < output.x as i32
        || col >= output.x as i32 + output.width as i32
    {
        return None;
    }
    Some(Position::new(col as u16, row as u16))
}

/// Follow a trusted captured cursor when a shared pane is taller than its passive view.
fn passive_capture_scroll_offset(
    line_count: usize,
    visible_rows: usize,
    cursor: Option<crate::tmux::PaneCursor>,
) -> u16 {
    let Some(cursor) = cursor else {
        return 0;
    };
    if !cursor.visible
        || !cursor.position_reliable
        || visible_rows == 0
        || usize::from(cursor.pane_height) <= visible_rows
    {
        return 0;
    }
    let origin = cursor.composite_pane0.map_or(0, |rect| rect.top as i64);
    let row = line_count as i64 - i64::from(cursor.pane_height) + origin + i64::from(cursor.y);
    if row < 0 || row >= line_count as i64 {
        return 0;
    }
    let (tail_top, _) = preview::visible_line_range(line_count, visible_rows, 0);
    let screen_top = line_count.saturating_sub(usize::from(cursor.pane_height));
    let top = (row as usize + 1)
        .saturating_sub(visible_rows)
        .max(screen_top)
        .min(tail_top);
    tail_top.saturating_sub(top).min(u16::MAX as usize) as u16
}

/// Rows each split half needs; a shorter preview stays single.
const SPLIT_MIN_HALF_ROWS: u16 = 6;

/// The split preview's rects: agent on top, a one-row divider, terminal below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SplitRects {
    pub(super) agent: Rect,
    pub(super) divider: Rect,
    pub(super) terminal: Rect,
}

/// Divide the preview, keeping both panes usable at extreme percentages.
pub(super) fn split_preview_rects(inner: Rect, terminal_percent: u16) -> Option<SplitRects> {
    let rows = inner.height.checked_sub(1)?;
    if rows < SPLIT_MIN_HALF_ROWS * 2 {
        return None;
    }
    let terminal = ((u32::from(rows) * u32::from(terminal_percent.min(100))) / 100) as u16;
    let terminal = terminal.clamp(SPLIT_MIN_HALF_ROWS, rows - SPLIT_MIN_HALF_ROWS);
    let agent = rows - terminal;
    Some(SplitRects {
        agent: Rect {
            height: agent,
            ..inner
        },
        divider: Rect {
            y: inner.y + agent,
            height: 1,
            ..inner
        },
        terminal: Rect {
            y: inner.y + agent + 1,
            height: terminal,
            ..inner
        },
    })
}

/// Pane lines to capture for the preview, accounting for the scrollback offset plus a
/// buffer so moderate scrolls don't force a fresh capture on every wheel tick.
fn capture_lines_for(height: u16, scroll_offset: u16) -> usize {
    // Off the live edge: capture the whole scrollback once so the snapshot stays put. A
    // window that grew per notch was re-anchored to the advancing live edge on every
    // capture, yanking the text under the reader toward the tail. `scroll_exceeds_cache`
    // still fires the single grow when reading begins; the render path then stops
    // refreshing while `preview_is_frozen`.
    //
    // Depth is at least `READING_CAPTURE_LINES` but grows with the offset, so a pane whose
    // `history-limit` exceeds the baseline stays readable to its top.
    if scroll_offset > 0 {
        let depth = (scroll_offset as usize).max(READING_CAPTURE_LINES as usize);
        return (height as usize)
            .saturating_add(depth)
            .saturating_add(CAPTURE_BUFFER as usize);
    }
    (height as usize).saturating_add(CAPTURE_BUFFER as usize)
}

/// Whether the preview holds its snapshot instead of following live output: true while
/// the user reads scrollback (`scroll_offset > 0`) or has a selection in flight
/// (`has_selection`). Applying the worker's bottom-anchored frames then would yank the
/// read position toward the tail or slide the drag anchors off their text.
fn preview_frozen(scroll_offset: u16, has_selection: bool) -> bool {
    scroll_offset > 0 || has_selection
}

/// Grace beyond the shared tmux operation deadline before a preview worker counts as
/// stalled. A healthy capture may spend the full deadline inside one logical sample, so
/// restarting earlier would overlap legitimate workers and multiply tmux load.
const WORKER_STALL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Fold one capture-worker cycle observation into a stall verdict. The worker dedupes
/// unchanged frames, so publication cannot prove liveness; its cycle counter advances
/// before each deadline-bounded sample. An unchanged counter is tolerated through the
/// deadline plus grace, after which the caller replaces the worker off the tmux hot path.
fn worker_stalled_step(
    cycles: u64,
    prior: Option<(u64, std::time::Instant)>,
    now: std::time::Instant,
) -> (bool, Option<(u64, std::time::Instant)>) {
    match prior {
        None => (false, Some((cycles, now))),
        Some((seen, _)) if cycles != seen => (false, Some((cycles, now))),
        Some((seen, at)) => (
            now.saturating_duration_since(at)
                >= crate::tmux::TMUX_COMMAND_TIMEOUT.saturating_add(WORKER_STALL_GRACE),
            Some((seen, at)),
        ),
    }
}

pub(super) fn passive_resize_invalidates_live_geometry(
    live_target: Option<&live_send::LiveSendTarget>,
    selected_session: Option<&str>,
    completed_session: &str,
) -> bool {
    live_target == Some(&live_send::LiveSendTarget::Agent)
        && selected_session == Some(completed_session)
}
/// Whether the cached capture window still covers the requested scroll: true when the
/// visible window plus BUFFER headroom would run past the end of the captured content.
fn scroll_exceeds_cache(cache_captured_lines: usize, height: u16, scroll_offset: u16) -> bool {
    let needed = (height as usize)
        .saturating_add(scroll_offset as usize)
        .saturating_add(CAPTURE_BUFFER as usize);
    needed > cache_captured_lines
}

/// Whether a capture handed back every line the pane holds, so re-capturing could not
/// grow it: `capture_lines_for` asks for `height + CAPTURE_BUFFER` (plus reading depth),
/// and a shorter result has hit the end of the content.
fn capture_is_exhausted(cache_captured_lines: usize, requested_lines: usize) -> bool {
    cache_captured_lines > 0 && cache_captured_lines < requested_lines
}
/// What the passive (non-live) preview sync should do this refresh for the
/// wanted `(session_id, cols, rows)` geometry.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PassiveResizeStep {
    /// The pane already matches; nothing to do (and any armed pending
    /// geometry was transient noise, so the caller drops it).
    InSync,
    /// First sighting of this geometry; remember it and wait one refresh
    /// before resizing.
    Arm,
    /// Same geometry wanted on two consecutive refreshes; resize now.
    Fire,
}

/// Debounce for the passive preview sync: resize only once the same geometry has been
/// wanted on two consecutive refreshes.
///
/// The `EnterLiveSend` / `SendMessage` handlers each draw one frame with a transient
/// toast that claims a bottom row, so that frame's output rect is a row shorter than the
/// frames either side. Chasing it resized the agent's pane down and straight back up
/// ~30ms later, and the double SIGWINCH made bottom-anchored agent UIs jump. Real
/// geometry changes land one refresh later, within the normal poll cadence.
fn passive_resize_step(
    want: &(String, u16, u16),
    synced: Option<&(String, u16, u16)>,
    pending: Option<&(String, u16, u16)>,
) -> PassiveResizeStep {
    if synced == Some(want) {
        PassiveResizeStep::InSync
    } else if pending == Some(want) {
        PassiveResizeStep::Fire
    } else {
        PassiveResizeStep::Arm
    }
}

/// What the fleet reconcile should do for one session wanting `(cols, rows)`. The fleet
/// debounces in `reconcile_passive_fleet`, so this only dedups: an already-synced,
/// declined or queued geometry is not re-sent.
#[derive(Debug, PartialEq, Eq)]
enum FleetPassiveStep {
    Skip,
    Queue,
}

fn fleet_passive_step(
    want: (u16, u16),
    synced: Option<(u16, u16)>,
    declined: Option<(u16, u16)>,
    queued: Option<(u16, u16)>,
) -> FleetPassiveStep {
    if synced == Some(want) || declined == Some(want) || queued == Some(want) {
        FleetPassiveStep::Skip
    } else {
        FleetPassiveStep::Queue
    }
}

/// How long a declined passive resize stays parked before the fleet retries it. Declines
/// come from a live attach or an active size owner and nothing announces when those go
/// away, so a bounded retry recovers within half a minute, at one attempt per interval.
pub(super) const PASSIVE_DECLINE_RETRY: Duration = Duration::from_secs(30);

/// Whether a pane observation contradicts an applied passive resize: taken after adoption
/// (the shared snapshot can lag our own resize) and showing a size other than the one we
/// applied. True means another client resized the window, so the synced entry must drop
/// and the reconcile re-assert the pane.
fn passive_synced_contradicted(
    synced: &super::PassiveSynced,
    observed: (u16, u16),
    observed_at: Instant,
) -> bool {
    observed_at > synced.adopted_at && observed != (synced.cols, synced.window_rows)
}

/// Clamp the user's preview scroll offset to what the freshly captured pane can render,
/// so it cannot drift into phantom territory when tmux history is shorter than
/// `MAX_PREVIEW_SCROLL`.
///
/// `visible_height` is the rendered output-body height the caller already computed
/// (`preview_visible_rows`), NOT the raw pane height: re-deriving it with a fixed `- 1`
/// over-counts the max offset by a row whenever the inner banner is hidden, stalling
/// live-follow one row early.
fn clamp_scroll_to_capture(
    scroll_offset: u16,
    captured_lines: usize,
    visible_height: usize,
) -> u16 {
    let real_max = captured_lines.saturating_sub(visible_height) as u16;
    scroll_offset.min(real_max)
}

fn spinner_running(created_at: &Timestamp) -> &'static str {
    spinners::dots()
        .set_interval(Duration::from_millis(220))
        .offset(session_offset(created_at))
        .current_frame()
}

fn spinner_waiting(created_at: &Timestamp) -> &'static str {
    spinners::orbit()
        .set_interval(Duration::from_millis(400))
        .offset(session_offset(created_at))
        .current_frame()
}

fn spinner_starting(created_at: &Timestamp) -> &'static str {
    spinners::breathe()
        .set_interval(Duration::from_millis(180))
        .offset(session_offset(created_at))
        .current_frame()
}

/// Slow `breathe` rattle for a freshly-stopped Idle session, the same animation as
/// Starting but slower and colored `theme.fresh_idle`, so it reads as a gentle reminder.
/// The phase offset uses `idle_entered_at` so sessions don't all sync to one frame.
fn spinner_idle_fresh(created_at: &Timestamp, idle_entered_at: Option<Timestamp>) -> &'static str {
    let offset_ts = idle_entered_at.unwrap_or(*created_at);
    spinners::breathe()
        .set_interval(Duration::from_millis(280))
        .offset(session_offset(&offset_ts))
        .current_frame()
}

/// Structured view row icon for a session. Centralizes the archive/snooze/ignore override
/// that kills the live spinner for sunk rows so the list reads as parked. Crate-visible so
/// tests can pin the override without the full render pipeline.
pub(crate) fn agent_row_icon(inst: &crate::session::Instance) -> &'static str {
    // A dormant (idle-reaped, resumable) structured worker gets its own glyph, taking
    // precedence over the raw status but yielding to the sink override below. See #2250.
    let icon = if inst.is_shown_dormant() {
        ICON_DORMANT
    } else {
        match inst.status {
            Status::Running => spinner_running(&inst.created_at),
            Status::Waiting => spinner_waiting(&inst.created_at),
            Status::Idle => ICON_IDLE,
            Status::Unknown => ICON_UNKNOWN,
            Status::Stopped => ICON_STOPPED,
            Status::Error => ICON_ERROR,
            Status::Starting => spinner_starting(&inst.created_at),
            Status::Deleting => ICON_DELETING,
            Status::Creating => spinner_starting(&inst.created_at),
        }
    };
    // Canonical operation failures and deletion remain visible on sunk rows.
    if matches!(inst.status, Status::Error | Status::Deleting) {
        return icon;
    }
    if inst.is_archived() || inst.is_snoozed() || inst.is_ignored() || inst.is_trashed() {
        ICON_STOPPED
    } else {
        icon
    }
}

/// Mode-specific glyph, color and modifier from canonical agent or pane observations.
/// Mode-independent decoration lives in [`decorate_row`].
struct RowSeed {
    icon: &'static str,
    color: Color,
    modifier: ratatui::style::Modifier,
}

/// How a view mode resolves a sunk row (archived / trashed / snoozed).
enum SunkRow {
    /// Agent status, including canonical Error and Deleting on sunk rows.
    AgentStatus(&'static str),
    /// Terminal / Tool: one muted glyph, unconditionally. These seeds describe pane
    /// liveness and carry no error affordance, so a delete-op status punching through
    /// would paint a bright "alive" row inside a shelf and still signal nothing.
    Pane,
}

/// The archive/trash, snooze and urgent overlays every view mode paints on top of its
/// [`RowSeed`], plus the matching title prefix. `sunk` says how this view resolves a sunk
/// row; see [`SunkRow`].
fn decorate_row(
    inst: &crate::session::Instance,
    seed: RowSeed,
    sunk: SunkRow,
    theme: &Theme,
) -> (&'static str, std::borrow::Cow<'static, str>, Style) {
    use ratatui::style::Modifier;
    use std::borrow::Cow;

    let mut icon = seed.icon;
    let mut style = Style::default().fg(seed.color).add_modifier(seed.modifier);

    let (sunk_icon, punches_through) = match sunk {
        SunkRow::AgentStatus(resting) => (
            resting,
            matches!(inst.status, Status::Error | Status::Deleting),
        ),
        SunkRow::Pane => (ICON_STOPPED, false),
    };
    if (inst.is_archived() || inst.is_trashed()) && !punches_through {
        // Archived and trashed rows render one uniform muted glyph whatever the pane
        // status was: the pane is dead, so painting it would mislead. The section header
        // is the textual cue, so this is a dim color with no italic modifier.
        icon = sunk_icon;
        style = Style::default().fg(theme.dimmed);
    } else if inst.is_snoozed() || inst.is_ignored() {
        // Ignored rows stay present and live, unlike archive and trash.
        icon = sunk_icon;
        style = Style::default()
            .fg(theme.dimmed)
            .add_modifier(Modifier::ITALIC)
            .add_modifier(Modifier::DIM);
    } else if inst.is_urgent() {
        style = Style::default()
            .fg(theme.error)
            .add_modifier(Modifier::BOLD)
            .add_modifier(Modifier::RAPID_BLINK);
    }

    // Prefix priority: archive (none) > snooze (`z `) > ignore (`i `) > urgent (`! `).
    let title_text = if inst.is_archived() || inst.is_trashed() {
        Cow::Owned(inst.title.clone())
    } else if inst.is_snoozed() {
        Cow::Owned(format!("z {}", inst.title))
    } else if inst.is_ignored() {
        Cow::Owned(format!("i {}", inst.title))
    } else if inst.is_urgent() {
        Cow::Owned(format!("! {}", inst.title))
    } else {
        Cow::Owned(inst.title.clone())
    };

    (icon, title_text, style)
}

/// Show canonical row errors and typed purge/trash failures on shelf placeholders.
fn push_shelf_error_lines(
    lines: &mut Vec<Line<'static>>,
    inst: Option<&crate::session::Instance>,
    theme: &Theme,
) {
    let Some(error) = inst
        .filter(|i| i.status == Status::Error)
        .and_then(|i| i.last_error.as_deref())
    else {
        return;
    };
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Error:",
        Style::default().fg(theme.error).bold(),
    )));
    for l in error.split('\n') {
        lines.push(Line::from(Span::styled(
            l.to_string(),
            Style::default().fg(theme.error),
        )));
    }
}

struct Placeholder<'a> {
    heading: &'static str,
    body: std::borrow::Cow<'static, str>,
    inst: Option<&'a crate::session::Instance>,
    hint: Option<Line<'static>>,
    wrap: bool,
}

fn render_placeholder(frame: &mut Frame, area: Rect, theme: &Theme, placeholder: Placeholder<'_>) {
    let Placeholder {
        heading,
        body,
        inst,
        hint,
        wrap,
    } = placeholder;
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            heading,
            Style::default().fg(theme.text).bold(),
        )),
        Line::from(""),
        Line::from(Span::styled(body, Style::default().fg(theme.dimmed))),
    ];
    push_shelf_error_lines(&mut lines, inst, theme);
    if let Some(hint) = hint {
        lines.push(Line::from(""));
        lines.push(hint);
    }
    let para = Paragraph::new(lines).alignment(Alignment::Center);
    let para = if wrap {
        para.wrap(Wrap { trim: false })
    } else {
        para
    };
    frame.render_widget(para, area);
}

fn press_hint(theme: &Theme, key: impl Into<String>, tail: &'static str) -> Line<'static> {
    Line::from(vec![
        Span::styled("Press ", Style::default().fg(theme.dimmed)),
        Span::styled(key.into(), Style::default().fg(theme.hint).bold()),
        Span::styled(tail, Style::default().fg(theme.dimmed)),
    ])
}

/// Per-row tag content plus the mode's max content width. The renderer right-pads
/// `content` to `max_width` so the bracket span is fixed-width across rows (`[fb  ]` vs
/// `[def ]`) and the activity column cannot reflow. `compute_row_tag` truncates to the
/// same cap, so `rendered()` never truncates.
pub(crate) struct RowTag {
    pub content: String,
    pub max_width: usize,
}

const BRANCH_TAG_WIDTH: usize = 12;

impl RowTag {
    /// The bracketed tag, right-padded to `max_width` terminal cells. Padding is measured
    /// by display width, so a wide glyph (`界`) or a combining mark still yields a bracket
    /// span of exactly `max_width + 2` cells.
    pub fn rendered(&self) -> String {
        // Cap first, then pad, both in painted cells: a `UnicodeWidthStr` pad overflows
        // the contract for scripts it scores below what ratatui spends. Grapheme-aligned,
        // so emoji + VS16 and skin-tone sequences stay whole.
        let content = prefix_within_width(&self.content, self.max_width);
        let pad = self.max_width.saturating_sub(rendered_width(content));
        format!("[{content}{}]", " ".repeat(pad))
    }
}

/// The per-row tag for an instance and mode, or `None` when this context renders none.
/// `Auto` only renders in all-profiles view; other modes render whenever their content
/// exists (`Branch` yields `None` without branch metadata).
pub(crate) fn compute_row_tag(
    inst: &crate::session::Instance,
    mode: RowTagMode,
    in_all_profiles_view: bool,
    one_letter_profile_tags: bool,
) -> Option<RowTag> {
    match mode {
        RowTagMode::None => None,
        RowTagMode::Auto if !in_all_profiles_view => None,
        RowTagMode::Auto | RowTagMode::Profile => {
            profile_row_tag(&inst.source_profile, one_letter_profile_tags)
        }
        RowTagMode::Sandbox => {
            if inst.is_sandboxed() {
                Some(RowTag {
                    content: "sb".to_string(),
                    max_width: 2,
                })
            } else {
                None
            }
        }
        RowTagMode::Branch => branch_row_tag(inst),
    }
}

fn profile_row_tag(profile: &str, one_letter: bool) -> Option<RowTag> {
    let code = profile_short_code(profile);
    if code.is_empty() {
        return None;
    }
    Some(RowTag {
        content: code,
        max_width: if one_letter { 1 } else { 4 },
    })
}

/// Whether the first letter of each Profile's code is enough to tell them apart.
pub(crate) fn distinct_profile_initials<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::HashSet::new();
    names
        .into_iter()
        .map(profile_short_code)
        .filter(|code| !code.is_empty())
        .all(|code| {
            let initial = prefix_within_width(&code, 1);
            !initial.is_empty() && seen.insert(initial.to_string())
        })
}

/// A single-repo branch tag that only repeats the session title is dropped.
fn branch_row_tag(inst: &crate::session::Instance) -> Option<RowTag> {
    if let Some(ws) = &inst.workspace_info {
        if ws.repos.len() <= 1 && ws.branch == inst.title {
            return None;
        }
        workspace_branch_row_tag(&ws.branch, ws.repos.len())
    } else {
        inst.worktree_info
            .as_ref()
            .filter(|w| w.branch != inst.title)
            .and_then(|w| plain_branch_row_tag(&w.branch))
    }
}

fn plain_branch_row_tag(branch: &str) -> Option<RowTag> {
    branch_tag_content(branch, BRANCH_TAG_WIDTH).map(|content| RowTag {
        content,
        max_width: BRANCH_TAG_WIDTH,
    })
}

fn workspace_branch_row_tag(branch: &str, repo_count: usize) -> Option<RowTag> {
    if repo_count <= 1 {
        return plain_branch_row_tag(branch);
    }
    let suffix = format!("+{repo_count}");
    let suffix_width = rendered_width(&suffix);
    if suffix_width >= BRANCH_TAG_WIDTH {
        return Some(RowTag {
            content: prefix_within_width(&suffix, BRANCH_TAG_WIDTH).to_string(),
            max_width: BRANCH_TAG_WIDTH,
        });
    }

    let branch_width = BRANCH_TAG_WIDTH - suffix_width;
    branch_tag_content(branch, branch_width).map(|mut content| {
        content.push_str(&suffix);
        RowTag {
            content,
            max_width: BRANCH_TAG_WIDTH,
        }
    })
}

fn branch_tag_content(branch: &str, max_width: usize) -> Option<String> {
    let last = branch.rsplit('/').next().unwrap_or("");
    // Cut in cells, not characters: `RowTag::rendered` caps the whole tag in cells, so a
    // character-sized cut lets a wide branch fill the cap and push the repo count off.
    let trimmed = prefix_within_width(last, max_width);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Compact display code for a profile name, for the per-row tag in all-profiles view.
///
/// Delimited names keep a short lead segment (at most three grapheme clusters) whole and
/// append the first cluster of each remaining segment, so siblings sharing an initial stay
/// distinguishable (`gna-main` -> `gnam`, `bsc-main` / `bso-main` -> `bscm` / `bsom`); a
/// longer lead contributes its initial only (`forit-backup` -> `fb`). Single-segment names
/// take their first three clusters (`default` -> `def`). The code is lowercased and cut to
/// four cells on a cluster boundary, measured as [`RowTag::rendered`] measures it, so a
/// case expansion (`İ`), a wide glyph or an emoji sequence cannot push the tag past
/// [`RowTag::max_width`]. Deterministic per name, so two profiles may share a code; the
/// full name still shows in the list title and the New/Restart dialogs.
pub(crate) fn profile_short_code(profile: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    const MAX_CELLS: usize = 4;
    let segments: Vec<&str> = profile
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .collect();
    let code: String = match segments.as_slice() {
        [] => String::new(),
        [single] => single.graphemes(true).take(3).collect(),
        [lead, rest @ ..] => {
            let mut code: String = if lead.graphemes(true).count() <= 3 {
                (*lead).to_string()
            } else {
                lead.graphemes(true).take(1).collect()
            };
            code.extend(rest.iter().filter_map(|s| s.graphemes(true).next()));
            code
        }
    };
    prefix_within_width(&code.to_lowercase(), MAX_CELLS).to_string()
}

/// Format a timestamp as a compact relative age (`3m`, `2h`, `4d`, `2mo`), empty for
/// `None` so callers can substitute unconditionally.
fn format_relative_age(ts: Option<Timestamp>) -> String {
    let Some(ts) = ts else {
        return String::new();
    };
    let now = Timestamp::now();
    let secs = (now - ts).whole_seconds();
    if secs <= 0 {
        return "<1m".to_string();
    }
    if secs < 60 {
        return "<1m".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m", mins);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{}h", hours);
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{}d", days);
    }
    let months = days / 30;
    format!("{}mo", months)
}

/// Format a remaining snooze as a compact countdown that fits `LAST_ACTIVITY_SLOT` (`23m`,
/// `1h`, `5d`), falling back to `<1m` so a sub-minute remainder reads as "about to wake".
/// The validator caps at 30 days, which the day branch covers.
fn format_snooze_remaining(delta: crate::time::Duration) -> String {
    let secs = delta.whole_seconds();
    if secs < 60 {
        return "<1m".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m", mins);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{}h", hours);
    }
    let days = hours / 24;
    format!("{}d", days)
}

/// Width reserved for the right-aligned column: 5 for the label (`"<1m"`, `"30mo"`) plus
/// one of left padding.
const LAST_ACTIVITY_SLOT: usize = 6;

/// Which of Live send's optional hints, `(scroll indicator, leader hint)`, fit beside the pieces
/// it always draws (`kept`: chip, exit chord, pull badge). The title takes what is left; where
/// even an empty title can't fit, the leader hint goes first, then the scroll indicator.
pub(super) fn live_hints_fit(
    width: usize,
    kept: usize,
    scroll: usize,
    leader: usize,
) -> (bool, bool) {
    (kept + scroll <= width, kept + scroll + leader <= width)
}

/// Trailing gap between the activity slot (or terminal-mode badge) and the pane's right
/// border, one cell, matching the breathing room other widgets leave around the border.
const LAST_ACTIVITY_RIGHT_MARGIN: usize = 1;

const SELECTED_ROW_CONTRAST_RATIO: f32 = 3.0;

fn selected_row_style(style: Style, theme: &Theme) -> Style {
    let Some(fg) = style.fg else {
        return style.fg(theme.text).bold();
    };
    if has_min_contrast(fg, theme.session_selection, SELECTED_ROW_CONTRAST_RATIO) {
        style.bold()
    } else {
        style.fg(theme.text).bold()
    }
}

/// Where the right-aligned activity column lives on a session row.
///
/// `prefix_width` is the display width of the spans already pushed, `list_width` the inner
/// width of the list pane, `slot_width` 0 when the age is empty, `badge_width` 0 when no
/// terminal-mode badge follows. `Some(pad)` is the padding to push between prefix and
/// column when it fits with the slot, the badge and `LAST_ACTIVITY_RIGHT_MARGIN`; `None`
/// means the row is too wide and the title wins.
fn activity_column_padding(
    prefix_width: usize,
    list_width: u16,
    slot_width: usize,
    badge_width: usize,
) -> Option<usize> {
    let trailing = slot_width + badge_width + LAST_ACTIVITY_RIGHT_MARGIN;
    let total = prefix_width.checked_add(trailing)?;
    if total <= list_width as usize {
        Some(list_width as usize - total)
    } else {
        None
    }
}

/// Fewest title cells kept before a row gives up its right-edge column.
const MIN_TITLE_CELLS: usize = 8;

/// Cells the title gets on a session row, and whether the row tag stays. `room` is what
/// is left after the prefix, `trailing` the right-edge column (age slot, badge, margin).
/// Space runs out in this order: the tag goes first, then the title shortens down to
/// `MIN_TITLE_CELLS`, then the column goes and the title takes all of `room`.
fn title_width_for_column(
    title_width: usize,
    room: usize,
    tag_width: usize,
    trailing: usize,
) -> (usize, bool) {
    if title_width + tag_width + trailing <= room {
        return (title_width, true);
    }
    let beside_column = room.saturating_sub(trailing);
    let budget = if beside_column >= MIN_TITLE_CELLS {
        beside_column
    } else {
        room
    };
    (title_width.min(budget), false)
}

const MAX_PLUGIN_STATUS_WIDTH: usize = 32;

const MAX_PLUGIN_STATUS_COUNT: usize = 16;

#[derive(Clone, Copy)]
struct PluginStatusSpan<'a> {
    text: &'a str,
    tone: Option<crate::plugin::ui_state::Tone>,
    width: usize,
    separator: usize,
}

struct PluginStatusPlan<'a> {
    spans: [Option<PluginStatusSpan<'a>>; MAX_PLUGIN_STATUS_COUNT],
    len: usize,
    width: usize,
}

impl<'a> PluginStatusPlan<'a> {
    fn iter(&self) -> impl Iterator<Item = PluginStatusSpan<'a>> + '_ {
        self.spans[..self.len].iter().flatten().copied()
    }
}

fn plan_plugin_statuses<'a>(
    statuses: impl Iterator<
        Item = (
            &'a str,
            &'a str,
            Option<crate::plugin::ui_state::Tone>,
            crate::plugin::ui_state::BadgePresentation,
        ),
    >,
    budget: usize,
) -> PluginStatusPlan<'a> {
    let mut plan = PluginStatusPlan {
        spans: [None; MAX_PLUGIN_STATUS_COUNT],
        len: 0,
        width: 0,
    };
    let budget = budget.min(MAX_PLUGIN_STATUS_WIDTH);
    let mut contributors = [None; MAX_PLUGIN_STATUS_COUNT];
    let mut candidates = [[None; MAX_PLUGIN_STATUS_COUNT]; MAX_PLUGIN_STATUS_COUNT];
    let mut counts = [0; MAX_PLUGIN_STATUS_COUNT];
    let mut contributor_count = 0;
    let mut rejected = std::collections::HashSet::new();
    let mut reserved = 0;
    for (position, (plugin, text, tone, presentation)) in statuses.enumerate() {
        let text_width = rendered_width(text);
        if text_width == 0 {
            continue;
        }
        let index = if let Some(index) = contributors[..contributor_count]
            .iter()
            .position(|id| *id == Some(plugin))
        {
            index
        } else {
            if contributor_count == MAX_PLUGIN_STATUS_COUNT || rejected.contains(plugin) {
                continue;
            }
            let cost = presentation.separator_width() + 1;
            if reserved + cost > budget {
                rejected.insert(plugin);
                continue;
            }
            let index = contributor_count;
            contributors[index] = Some(plugin);
            contributor_count += 1;
            reserved += cost;
            index
        };
        if counts[index] < MAX_PLUGIN_STATUS_COUNT {
            candidates[index][counts[index]] =
                Some((position, text, tone, presentation, text_width));
            counts[index] += 1;
        }
    }
    let mut truncated = false;

    for round in 0..MAX_PLUGIN_STATUS_COUNT {
        let mut order = [(usize::MAX, 0); MAX_PLUGIN_STATUS_COUNT];
        let mut count = 0;
        for (index, queue) in candidates[..contributor_count].iter().enumerate() {
            if let Some((position, _, _, _, _)) = queue[round] {
                order[count] = (position, index);
                count += 1;
            }
        }
        if count == 0 {
            break;
        }
        order[..count].sort_unstable_by_key(|&(position, _)| position);
        for &(_, index) in &order[..count] {
            if plan.len == MAX_PLUGIN_STATUS_COUNT {
                return plan;
            }
            let (_, text, tone, presentation, text_width) = candidates[index][round].unwrap();
            let separator = presentation.separator_width();
            if round == 0 {
                reserved -= separator + 1;
            }
            let reserve = if round == 0 { reserved } else { 0 };
            let available = budget
                .saturating_sub(plan.width + reserve)
                .saturating_sub(separator);
            if available == 0 {
                truncated = true;
                continue;
            }
            let visible_width = text_width.min(available);
            plan.spans[plan.len] = Some(PluginStatusSpan {
                text,
                tone,
                width: visible_width,
                separator,
            });
            plan.len += 1;
            plan.width += separator + visible_width;
            if visible_width < text_width {
                truncated = true;
                if round != 0 {
                    return plan;
                }
            }
        }
        if truncated {
            break;
        }
    }

    plan
}

/// The activity column's text: remaining snooze, else the age of a
/// resting (Idle or Unknown) row, else blank. `last_accessed_at` is only a fallback for a
/// missing `idle_entered_at`; on an active row it reads as idle time.
fn row_age(inst: &crate::session::Instance) -> String {
    if let Some(remaining) = inst.snooze_remaining() {
        return format_snooze_remaining(remaining);
    }
    if !matches!(inst.status, Status::Idle | Status::Unknown) {
        return String::new();
    }
    format_relative_age(inst.idle_entered_at.or(inst.last_accessed_at))
}

impl HomeView {
    /// Lay out the active view and refresh the hit regions for the next input event.
    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        update_bar: Option<UpdateBar<'_>>,
    ) {
        self.painted_confirmation = None;
        self.painted_rows = None;
        // Hidden bars and takeover views must not retain clickable regions.
        self.footer_buttons.clear();
        self.tips_badge_rect = None;
        self.web_link_rect = None;
        self.telemetry_ask_targets.clear();
        self.setting_notice_dismiss = None;
        self.update_bar_drawn = false;
        if !self.show_shortcut_bar {
            self.footer_hover = None;
            self.tips_badge_hovered = false;
        }
        self.collapse_button_area = Rect::default();
        self.expand_strip_area = Rect::default();
        self.divider_row = None;
        self.main_area_height = 0;
        if self.has_non_live_send_overlay()
            && matches!(
                self.drag_state,
                Some(DragKind::ListDivider | DragKind::StackedListDivider)
            )
        {
            self.handle_drag_end();
        }
        // Hyperlink cells are per-frame: a takeover view or a link-free preview must
        // leave none behind for the backend to re-emit. Recover from poison rather than
        // skip, or the last recorded set would be re-wrapped over unrelated cells forever.
        self.hyperlink_cells
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        if let Some(ref serve) = self.serve_view {
            self.divider_col = None;
            self.main_area_width = 0;
            serve.render(frame, area, theme);
            return;
        }
        if self.sidebar_source != crate::tui::session_feed::SidebarSource::Daemon {
            self.list_inner_area = Rect::default();
            self.shelf_inner_area = Rect::default();
            self.preview_area = Rect::default();
            self.preview_pane_area = Rect::default();
            self.preview_outer_area = Rect::default();
            self.divider_col = None;
            self.main_area_width = 0;
            if self.sidebar_source == crate::tui::session_feed::SidebarSource::Disconnected {
                frame.render_widget(Clear, area);
                crate::tui::dialogs::ConnectionsView::offline(
                    self.offline_attention,
                    self.runtime_failure_reason.as_deref(),
                    matches!(
                        self.dashboard_launch,
                        Some(crate::tui::dialogs::DashboardLaunch::Failed { .. })
                    ),
                )
                .render(frame, area, theme);
                return;
            }
            let message = if self.dashboard_stop.is_some() {
                "Connecting to runtime…\n\nEnter: back to the Web dashboard stop   q: Quit"
            } else if self.dashboard_launch.is_some() {
                "Connecting to runtime…\n\nEnter: back to the Web dashboard start   q: Quit"
            } else {
                "Connecting to runtime…\n\nq: Quit"
            };
            frame.render_widget(
                Paragraph::new(message)
                    .style(Style::default().fg(theme.dimmed))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .padding(Padding::horizontal(1)),
                    )
                    .wrap(Wrap { trim: false }),
                area,
            );
            return;
        }

        // Settings view takes over the whole screen
        if let Some(ref mut settings) = self.settings_view {
            self.divider_col = None;
            self.main_area_width = 0;
            settings.render(frame, area, theme);
            // Render unsaved changes confirmation dialog over settings
            if self.settings_close_confirm {
                if let Some(dialog) = &mut self.confirm_dialog {
                    dialog.render(frame, area, theme);
                    if !area.is_empty() {
                        self.painted_confirmation = Some(ConfirmationToken {
                            dialog: dialog.presentation_id(),
                            input: self.confirmation_input_revision,
                        });
                    }
                }
            }
            return;
        }

        // Diff view takes over the whole screen
        if self.diff_view.is_some() {
            self.preview_area = Rect::default();
            self.preview_pane_area = Rect::default();
            self.preview_outer_area = Rect::default();
            self.diff_area = self.active_diff_area(area);
        }
        if let Some(ref mut diff) = self.diff_view {
            // Compute diff for selected file if not cached
            let _ = diff.get_current_diff();
            if diff.selected_file_is_markdown() {
                let _ = diff.get_current_file_contents();
            }

            // No list/preview divider exists while the diff takeover owns the screen;
            // clear it so a stale value can't hit-test as draggable.
            self.divider_col = None;
            self.main_area_width = 0;

            diff.render(frame, area, theme);
            return;
        }

        // Scrape the last prompt for the footer (throttled; a no-op unless the
        // Ctrl+L toggle is on and a session is selected). The owned line is shown
        // just above the status bar.
        self.refresh_last_prompt();
        let last_prompt = self.last_prompt_footer_line();

        // Keep temporary feedback and the leader menu available with the bar hidden.
        let has_status_bar = self.show_shortcut_bar
            || self.status_flash_text().is_some()
            || (self.live_send.is_some() && self.live_send_pending_leader)
            || self.hidden_pull.is_some();
        let has_update_bar = update_bar.is_some();
        // Live send relays `+` and `-` to the agent, so the question waits until it ends.
        let show_telemetry_ask = self.telemetry_ask && !self.is_live_send_capturing();
        let setting_notice = if self.is_live_send_capturing() {
            None
        } else {
            self.current_setting_notice_text()
                .map(|text| self.setting_notice_rows(&text, area.width))
        };
        let mut constraints = vec![Constraint::Min(0)];
        if last_prompt.is_some() {
            constraints.push(Constraint::Length(1)); // last-prompt footer
        }
        if show_telemetry_ask {
            constraints.push(Constraint::Length(1));
        }
        if let Some(rows) = &setting_notice {
            constraints.push(Constraint::Length(rows.len() as u16));
        }
        if has_status_bar {
            constraints.push(Constraint::Length(1));
        }
        if has_update_bar {
            constraints.push(Constraint::Length(1)); // update bar
        }
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);

        let mut next_row = 1;
        let last_prompt_idx = last_prompt.as_ref().map(|_| {
            let i = next_row;
            next_row += 1;
            i
        });
        let telemetry_ask_idx = show_telemetry_ask.then(|| {
            let i = next_row;
            next_row += 1;
            i
        });
        let setting_notice_idx = setting_notice.as_ref().map(|_| {
            let i = next_row;
            next_row += 1;
            i
        });
        let status_idx = has_status_bar.then(|| {
            let i = next_row;
            next_row += 1;
            i
        });
        let update_bar_idx = has_update_bar.then_some(next_row);

        // The diagnostics strip docks under the session-list column (see
        // `diagnostics_dock`) so it stays narrow and the preview keeps its height.
        let content_area = main_chunks[0];
        let available_width = content_area.width;
        self.main_area_width = available_width;
        self.main_area_height = content_area.height;
        // `one_pane` already gives the narrow screen to a single pane, so a collapsed
        // sidebar there would only shrink it to a three-column strip plus preview.
        let narrow_layout = self.narrow_layout;
        let narrow = responsive::is_narrow(available_width, self.narrow_breakpoint);
        let single_pane_narrow = narrow && matches!(narrow_layout, NarrowLayout::OnePane);
        // A collapsed strip leaves enough preview space even on narrow terminals.
        if self.sidebar_collapsed && !single_pane_narrow {
            self.divider_col = None;
            let strip_width = responsive::COLLAPSED_STRIP_WIDTH.min(available_width);
            let (strip_area, preview_area) =
                sidebar_areas(content_area, strip_width, 0, self.sidebar_position);
            // Clear hidden list hit targets before drawing the strip.
            self.list_area = Rect::default();
            self.list_inner_area = Rect::default();
            self.shelf_inner_area = Rect::default();
            // Preview keeps full height; the strip docks under the collapsed
            // list column.
            let strip_col = self.diagnostics_dock(frame, strip_area, theme);
            self.render_collapsed_strip(frame, strip_col, theme);
            self.render_preview(frame, preview_area, theme);
        } else if narrow {
            self.divider_col = None;
            match responsive::narrow_arrangement(
                narrow_layout,
                content_area.height,
                self.list_height,
                self.preview_pane_active(),
            ) {
                responsive::NarrowArrangement::ListOnly => {
                    self.hide_preview();
                    // The list owns the screen, so the strip docks under the full area.
                    let list_rect = self.diagnostics_dock(frame, content_area, theme);
                    self.render_list(frame, list_rect, theme, ListLayout::Full);
                }
                responsive::NarrowArrangement::PreviewOnly => {
                    self.hide_list();
                    self.render_preview(frame, content_area, theme);
                }
                responsive::NarrowArrangement::Split(list_height) => {
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([
                            Constraint::Length(list_height),
                            Constraint::Min(responsive::STACKED_PREVIEW_MIN),
                        ])
                        .split(content_area);

                    self.divider_row =
                        (chunks[0].height > 0 && chunks[1].height > 0 && content_area.width > 0)
                            .then_some(chunks[1].y);

                    // Stacked: the list sits above the preview, so there is no column to
                    // dock under; the strip spans the list's width.
                    let list_rect = self.diagnostics_dock(frame, chunks[0], theme);
                    self.render_list(frame, list_rect, theme, ListLayout::Stacked);
                    self.render_preview(frame, chunks[1], theme);
                }
            }
        } else {
            // Side-by-side: cap list width so the preview pane keeps its
            // usability floor (PREVIEW_MIN_WIDTH).
            let effective_list_width = self
                .list_width
                .min(available_width.saturating_sub(responsive::PREVIEW_MIN_WIDTH))
                .max(10);
            let (list_area, preview_area) = sidebar_areas(
                content_area,
                effective_list_width,
                responsive::PREVIEW_MIN_WIDTH,
                self.sidebar_position,
            );

            self.divider_col = Some(match self.sidebar_position {
                SidebarPosition::Left => preview_area.x,
                SidebarPosition::Right => preview_area.right().saturating_sub(1),
            });

            // Strip docks under the list column; the preview keeps full height.
            let list_rect = self.diagnostics_dock(frame, list_area, theme);
            let layout = ListLayout::Horizontal(self.sidebar_position);
            self.render_list(frame, list_rect, theme, layout);
            self.render_preview(frame, preview_area, theme);
        }
        if matches!(self.drag_state, Some(DragKind::ListDivider)) && self.divider_col.is_none()
            || matches!(self.drag_state, Some(DragKind::StackedListDivider))
                && self.divider_row.is_none()
        {
            self.handle_drag_end();
        }
        if let (Some(idx), Some(text)) = (last_prompt_idx, last_prompt.as_deref()) {
            self.render_last_prompt_footer(frame, main_chunks[idx], theme, text);
        }
        if let Some(idx) = telemetry_ask_idx {
            self.render_telemetry_ask(frame, main_chunks[idx], theme);
        }
        if let (Some(idx), Some(rows)) = (setting_notice_idx, setting_notice.as_deref()) {
            self.render_setting_notice(frame, main_chunks[idx], theme, rows);
        }
        if let Some(idx) = status_idx {
            self.render_status_bar(frame, main_chunks[idx], theme);
        } else if !self.live_send_pending_leader && self.hovered_link().is_some() {
            // Overlay the border so hovering cannot move the link out from under the pointer.
            let row = Rect::new(
                content_area.x,
                content_area.bottom().saturating_sub(1),
                content_area.width,
                content_area.height.min(1),
            );
            frame.render_widget(Clear, row);
            self.render_status_bar(frame, row, theme);
        }

        if let (Some(idx), Some(bar)) = (update_bar_idx, update_bar) {
            let row = main_chunks[idx];
            self.render_update_bar(frame, row, theme, bar);
            // A terminal too small for every footer row can leave this one empty.
            self.update_bar_drawn = !row.is_empty();
        }

        // Render dialogs on top
        if self.show_help {
            let live_on_enter = self.help_live_on_enter().unwrap_or(matches!(
                self.profile_default_attach_mode,
                crate::session::AttachMode::LiveSend
            ));
            HelpOverlay::render(
                frame,
                area,
                theme,
                self.sort_order,
                self.strict_hotkeys,
                live_on_enter,
                &mut self.help_scroll,
            );
        }

        macro_rules! render_dialogs {
            ($($field:ident),* $(,)?) => {
                $(
                    if let Some(dialog) = &mut self.$field {
                        dialog.render(frame, area, theme);
                        self.painted_confirmation = None;
                    }
                )*
            };
        }

        render_dialogs!(new_dialog);
        if self.snooze_duration_dialog.is_none() {
            if let Some(dialog) = &mut self.confirm_dialog {
                dialog.render(frame, area, theme);
                if !area.is_empty() {
                    self.painted_confirmation = Some(ConfirmationToken {
                        dialog: dialog.presentation_id(),
                        input: self.confirmation_input_revision,
                    });
                }
            }
        }
        if let Some(pending) = &mut self.unified_delete_dialog {
            pending.dialog.render(frame, area, theme);
            if !area.is_empty() {
                self.painted_confirmation = Some(ConfirmationToken {
                    dialog: pending.dialog.presentation_id(),
                    input: self.confirmation_input_revision,
                });
            }
        }
        if let Some(dialog) = &mut self.group_delete_options_dialog {
            dialog.render(frame, area, theme);
            if !area.is_empty() {
                self.painted_confirmation = Some(ConfirmationToken {
                    dialog: dialog.presentation_id(),
                    input: self.confirmation_input_revision,
                });
            }
        }
        render_dialogs!(
            rename_dialog,
            worktree_name_dialog,
            sandbox_login_dialog,
            mcp_login_dialog,
            new_group_dialog,
            restart_dialog,
            extension_install_dialog,
            hooks_install_dialog,
            volume_ignores_glob_dialog,
            repo_trust_dialog,
            welcome_dialog,
            no_agents_dialog,
            changelog_dialog,
            tips_dialog,
        );
        if let Some(view) = &self.connections_view {
            let web = self.connections_web_state(Some(view.web()));
            let daemon = self.daemon_attention();
            let reason = self.version_skew_detail();
            if let Some(view) = &mut self.connections_view {
                view.set_reason(reason);
                view.refresh(daemon, web);
            }
        }
        render_dialogs!(connections_view);
        // Under the info dialog: a refused resubmit reopens it beneath the refusal.
        if let Some((dialog, _)) = &mut self.create_hook_failed {
            dialog.render(frame, area, theme);
        }
        if self.snooze_duration_dialog.is_none() {
            render_dialogs!(info_dialog);
        }
        render_dialogs!(snooze_duration_dialog);
        render_dialogs!(session_filter_dialog);
        if self.snooze_duration_dialog.is_some() {
            render_dialogs!(info_dialog);
            if let Some(dialog) = &mut self.confirm_dialog {
                dialog.render(frame, area, theme);
                if !area.is_empty() {
                    self.painted_confirmation = Some(ConfirmationToken {
                        dialog: dialog.presentation_id(),
                        input: self.confirmation_input_revision,
                    });
                }
            }
        }
        render_dialogs!(
            profile_picker_dialog,
            group_picker_dialog,
            sort_picker_dialog,
            attach_project_dialog,
            project_session_picker_dialog,
            projects_dialog,
            plugin_manager_dialog,
            skills_manager_dialog,
            command_palette,
            tool_picker_dialog,
            send_message_dialog,
            permission_response_dialog,
            agent_question_dialog,
            update_confirm_dialog,
            context_menu,
        );
    }

    /// Clear the preview's rects and stop its capture, for a layout that draws only the
    /// list. A stale rect would keep resolving clicks and wheel scrolls at a pane that is
    /// no longer painted.
    fn hide_preview(&mut self) {
        self.preview_area = Rect::default();
        self.preview_pane_area = Rect::default();
        self.preview_outer_area = Rect::default();
        self.sync_preview_capture_worker(None);
        self.sync_split_capture_worker(None);
    }

    /// Clear the list's rects and diagnostics strip for a layout that draws only the
    /// preview.
    fn hide_list(&mut self) {
        self.list_area = Rect::default();
        self.list_inner_area = Rect::default();
        self.shelf_inner_area = Rect::default();
        self.diagnostics_area = Rect::default();
    }

    /// Dock the diagnostics strip under the session-list column: carve
    /// `DIAGNOSTICS_STRIP_HEIGHT` rows off the bottom of `column`, render there, and return
    /// the reduced rect. Returns `column` unchanged when the strip is hidden or the column
    /// cannot spare the rows, so the list is never starved below one row.
    fn diagnostics_dock(&mut self, frame: &mut Frame, column: Rect, theme: &Theme) -> Rect {
        self.diagnostics_area = Rect::default();
        if !self.show_diagnostics || column.height <= DIAGNOSTICS_STRIP_HEIGHT {
            return column;
        }
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(DIAGNOSTICS_STRIP_HEIGHT),
            ])
            .split(column);
        crate::tui::components::diagnostics::render(
            frame,
            rows[1],
            theme,
            &self.metrics,
            self.diagnostics_hovered,
        );
        self.diagnostics_area = rows[1];
        rows[0]
    }

    fn active_diff_area(&self, area: Rect) -> Rect {
        let Some(diff) = &self.diff_view else {
            return Rect::default();
        };

        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(10),
                Constraint::Length(3),
            ])
            .split(area);
        let content_area = layout[1];
        let effective_file_list_width = diff
            .file_list_width
            .min(content_area.width.saturating_sub(40))
            .max(5);
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(effective_file_list_width),
                Constraint::Min(40),
            ])
            .split(content_area);
        Block::default().borders(Borders::ALL).inner(panes[1])
    }

    /// Click-to-expand strip showing the expansion direction and session count.
    fn render_collapsed_strip(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.expand_strip_area = area;
        let border_color = match self.view_mode {
            ViewMode::Structured => theme.border,
            ViewMode::Terminal | ViewMode::Tool(_) => theme.terminal_border,
        };
        let block = Block::default()
            .borders(ListLayout::Horizontal(self.sidebar_position).list_borders())
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let mut lines = vec![
            Line::from(Span::styled(
                match self.sidebar_position {
                    SidebarPosition::Left => "\u{00BB}",
                    SidebarPosition::Right => "\u{00AB}",
                },
                Style::default().fg(theme.hint).bold(),
            )),
            Line::from(""),
        ];
        // Session count stacked one digit per row, since the strip is a
        // single cell wide.
        for ch in self.instances().len().to_string().chars() {
            lines.push(Line::from(Span::styled(
                ch.to_string(),
                Style::default().fg(theme.dimmed),
            )));
        }
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), inner);
    }

    /// The `web ↗` link on the list's top border, right-aligned before the collapse button,
    /// drawn only where it clears the title. aoe's click handler opens it, so the token-bearing
    /// URL stays out of the cells, unlike an OSC 8 target a terminal would show on hover.
    fn render_web_link(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        borders: Borders,
        title_end: u16,
        theme: &Theme,
    ) {
        const LABEL: &str = "web \u{2197}";
        if self.web_dashboard_link().is_none() {
            return;
        }
        let label_width = unicode_width::UnicodeWidthStr::width(LABEL) as u16;
        // One blank column each side, the right one shared with the collapse button's.
        let end = if self.collapse_button_area.is_empty() {
            area.right()
                .saturating_sub(u16::from(borders.contains(Borders::RIGHT)) + 1)
        } else {
            self.collapse_button_area.x
        };
        let x = end.saturating_sub(label_width);
        if x <= title_end || area.height == 0 {
            return;
        }
        let rect = Rect::new(x, area.y, label_width, 1);
        let buf = frame.buffer_mut();
        buf.set_string(x - 1, area.y, " ", Style::default());
        let hovered =
            self.web_link_clickable() && self.web_link_hover.current_in(&[rect]).is_some();
        // Hint is too faint on some themes' selection background, so hover lifts it to text.
        let fg = if hovered { theme.text } else { theme.hint };
        buf.set_string(x, area.y, LABEL, Style::default().fg(fg));
        if hovered {
            paint_hover_bg(frame, rect, theme.selection);
        }
        self.web_link_rect = Some(rect);
    }

    /// Paint list rows and record hit regions, leaving the shared border to the preview.
    fn render_list(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, layout: ListLayout) {
        self.list_area = area;
        let profile = self.active_profile_display();
        let prefix = match &self.view_mode {
            ViewMode::Structured => "aoe".to_owned(),
            ViewMode::Terminal => "Terminals".to_owned(),
            ViewMode::Tool(name) => format!("Tool: {name}"),
        };
        let mut title = compose_list_title(
            &prefix,
            profile,
            self.group_by,
            self.sort_order,
            self.web_plugin_sort,
        );
        if self.needs_you_only {
            title.insert_str(title.len() - 1, " · needs you");
        }
        if self.sessions_filter.is_active() {
            title.insert_str(title.len() - 1, " · filtered");
        }
        if !self.legacy_duplicate_reports.is_empty() {
            // Fail-closed surface (#3459): ambiguous copies are hidden from
            // the list, so without this marker the loss is silent.
            let count = self.legacy_duplicate_reports.len();
            let plural = if count == 1 { "" } else { "s" };
            title.push_str(&format!("  \u{26a0} {count} ambiguous session{plural}"));
        }
        let (border_color, title_color) = match self.view_mode {
            ViewMode::Structured => (theme.border, theme.title),
            ViewMode::Terminal | ViewMode::Tool(_) => {
                (theme.terminal_border, theme.terminal_border)
            }
        };
        let borders = layout.list_borders();
        // The Suggested row and the Archived / Trash sections render in a pinned bottom
        // shelf instead of scrolling with the list. They are a contiguous suffix of
        // `flat_items` starting at `list_len`, with a divider between; when that divider
        // shows it carries the sort indicator, so the bottom-border copy is suppressed.
        let shelf_start = self.shelf_start();
        let list_len = shelf_start.unwrap_or(self.flat_items.len());
        let show_divider = shelf_start.is_some() && list_len > 0;
        // Sort indicator rides `title_bottom`; ratatui only renders it when the
        // BOTTOM border exists, so it yields in stacked mode (still reachable via `s`).
        let sort_indicator = format!(" sort: {} ", self.sort_order.label());
        let title_end = area.x
            + u16::from(borders.contains(Borders::LEFT))
            + unicode_width::UnicodeWidthStr::width(title.as_str()) as u16;
        let mut block = Block::default()
            .borders(borders)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .title(title)
            .title_style(Style::default().fg(title_color).bold())
            .padding(Padding::horizontal(1));
        if borders.contains(Borders::BOTTOM) && !show_divider {
            block = block.title_bottom(
                Line::from(Span::styled(
                    sort_indicator,
                    Style::default().fg(theme.dimmed),
                ))
                .right_aligned(),
            );
        }

        let inner = block.inner(area);
        self.list_inner_area = inner;
        // Zeroed by default; the shelf branch sets it when a shelf is drawn, so the
        // early-return paths leave no stale rect that could resolve a click to an undrawn
        // shelf row.
        self.shelf_inner_area = Rect::default();
        frame.render_widget(block, area);

        // Keep the collapse button inside the outer border when one is present.
        let collapse_label = match self.sidebar_position {
            SidebarPosition::Left => " « ",
            SidebarPosition::Right => " » ",
        };

        const COLLAPSE_LABEL_WIDTH: u16 = 3;
        // Columns kept clear for the title that shares this top border row, so
        // the collapse affordance only draws when it won't collide with it.
        const COLLAPSE_LABEL_TITLE_RESERVE: u16 = 6;
        // The full-width narrow layout already shows one pane, so it has nothing to
        // collapse to and draws no affordance.
        if layout != ListLayout::Full
            && area.width > COLLAPSE_LABEL_WIDTH + COLLAPSE_LABEL_TITLE_RESERVE
        {
            let btn_rect = Rect {
                x: area.right()
                    - COLLAPSE_LABEL_WIDTH
                    - u16::from(borders.contains(Borders::RIGHT)),
                y: area.y,
                width: COLLAPSE_LABEL_WIDTH,
                height: 1,
            };
            self.collapse_button_area = btn_rect;
            frame.render_widget(
                Paragraph::new(Span::styled(
                    collapse_label,
                    Style::default().fg(theme.hint).bold(),
                )),
                btn_rect,
            );
        }
        self.render_web_link(frame, area, borders, title_end, theme);

        if !self.has_instances() && !self.has_any_groups() && self.flat_items.is_empty() {
            let empty_text = vec![
                Line::from(""),
                Line::from("No sessions yet").style(Style::default().fg(theme.dimmed)),
                Line::from(""),
                Line::from("Press 'n' to create one").style(Style::default().fg(theme.hint)),
                Line::from("or 'aoe add .'").style(Style::default().fg(theme.hint)),
            ];
            let para = Paragraph::new(empty_text).alignment(Alignment::Center);
            frame.render_widget(para, inner);
            if !inner.is_empty() {
                self.painted_rows = Some(self.rows_paint());
            }
            return;
        }

        // Split the inner area into the scrolling workspace list, an optional
        // divider carrying the sort indicator, and the pinned bottom shelf that
        // holds the Trash / Archived sections. With no shelf this reduces to the
        // list filling `inner`, identical to the pre-shelf layout.
        const SHELF_MIN_ROWS: usize = 2;
        let inner_h = inner.height as usize;
        let (list_region, divider_y, shelf_region) = if shelf_start.is_some() {
            let shelf_len = self.flat_items.len() - list_len;
            let divider_rows = if show_divider { 1 } else { 0 };
            // Keep the shelf near 40% of the pane at most so an expanded Trash
            // can't crowd out the workspace list, but always leave room for the
            // two section headers.
            let shelf_cap = ((inner_h * 2) / 5).max(SHELF_MIN_ROWS);
            let shelf_budget = inner_h.saturating_sub(divider_rows);
            let shelf_visible = shelf_len.min(shelf_cap).min(shelf_budget);
            let list_h = inner_h.saturating_sub(shelf_visible + divider_rows);
            let list_region = Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: list_h as u16,
            };
            let divider_y = show_divider.then_some(inner.y + list_h as u16);
            let shelf_region = Rect {
                x: inner.x,
                y: inner.y + (list_h + divider_rows) as u16,
                width: inner.width,
                height: shelf_visible as u16,
            };
            (list_region, divider_y, shelf_region)
        } else {
            (inner, None, Rect::default())
        };
        self.list_inner_area = list_region;
        self.shelf_inner_area = shelf_region;

        let hover_idx = self.hovered_index();
        let pin_gutter = self.pin_gutter();
        let needs_you = self.needs_you_counts();

        // --- Workspace list (every row before the shelf) ---
        let list_visible_height = if self.search_bar_visible() {
            (list_region.height as usize).saturating_sub(1)
        } else {
            list_region.height as usize
        };
        // The cursor may be parked in the shelf; clamp it to the last list row
        // for scroll purposes so the list keeps a stable offset instead of
        // trying to scroll to a shelf index. No list row ends up selected in
        // that case, because the real `self.cursor` never matches a list index.
        let list_cursor = self.cursor.min(list_len.saturating_sub(1));
        let scroll = crate::tui::components::scroll::calculate_scroll(
            list_len,
            list_cursor,
            list_visible_height,
        );

        let mut lines: Vec<Line> = Vec::new();
        if scroll.has_more_above {
            lines.push(Line::from(Span::styled(
                format!("  [{} more above]", scroll.scroll_offset),
                Style::default().fg(theme.dimmed),
            )));
        }
        for (i, item) in self.flat_items[..list_len]
            .iter()
            .skip(scroll.scroll_offset)
            .take(scroll.list_visible)
            .enumerate()
        {
            let abs_idx = i + scroll.scroll_offset;
            let is_selected = self.is_sidebar_item_selected(item, abs_idx);
            let is_hovered = !is_selected && Some(abs_idx) == hover_idx;
            let is_match =
                !self.search_matches.is_empty() && self.search_matches.contains(&abs_idx);
            let mut line = self.render_list_line(
                item,
                is_selected,
                is_match,
                theme,
                inner.width,
                pin_gutter,
                &needs_you,
            );
            // Selection wins over hover, so the already-selected row under the
            // mouse keeps the brighter selected background.
            if is_selected || is_hovered {
                let pad = (inner.width as usize).saturating_sub(line.width());
                if pad > 0 {
                    line.spans.push(Span::raw(" ".repeat(pad)));
                }
                let bg = if is_selected {
                    theme.session_selection
                } else {
                    theme.selection
                };
                line = line.style(Style::default().bg(bg));
            }
            lines.push(line);
        }
        if scroll.has_more_below {
            let remaining = list_len - scroll.scroll_offset - scroll.list_visible;
            lines.push(Line::from(Span::styled(
                format!("  [{} more below]", remaining),
                Style::default().fg(theme.dimmed),
            )));
        }
        frame.render_widget(Paragraph::new(lines), list_region);

        // --- Divider between the workspace list and pinned shelf ---
        if let Some(dy) = divider_y {
            let divider = Line::from(Span::styled(
                "─".repeat(list_region.width as usize),
                Style::default().fg(theme.border),
            ));
            frame.render_widget(
                Paragraph::new(divider),
                Rect {
                    x: list_region.x,
                    y: dy,
                    width: list_region.width,
                    height: 1,
                },
            );
        }

        // --- Pinned shelf (Trash / Archived sections), scrolled on its own ---
        if shelf_start.is_some() && shelf_region.height > 0 {
            let shelf_items = &self.flat_items[list_len..];
            let shelf_visible = shelf_region.height as usize;
            let shelf_cursor = self
                .cursor
                .saturating_sub(list_len)
                .min(shelf_items.len().saturating_sub(1));
            let sscroll = crate::tui::components::scroll::calculate_scroll(
                shelf_items.len(),
                shelf_cursor,
                shelf_visible,
            );
            let mut slines: Vec<Line> = Vec::new();
            if sscroll.has_more_above {
                slines.push(Line::from(Span::styled(
                    format!("  [{} more above]", sscroll.scroll_offset),
                    Style::default().fg(theme.dimmed),
                )));
            }
            for (i, item) in shelf_items
                .iter()
                .skip(sscroll.scroll_offset)
                .take(sscroll.list_visible)
                .enumerate()
            {
                let abs_idx = list_len + sscroll.scroll_offset + i;
                let is_selected = self.is_sidebar_item_selected(item, abs_idx);
                let is_hovered = !is_selected && Some(abs_idx) == hover_idx;
                let is_match =
                    !self.search_matches.is_empty() && self.search_matches.contains(&abs_idx);
                let mut line = self.render_list_line(
                    item,
                    is_selected,
                    is_match,
                    theme,
                    inner.width,
                    pin_gutter,
                    &needs_you,
                );
                if is_selected || is_hovered {
                    let pad = (inner.width as usize).saturating_sub(line.width());
                    if pad > 0 {
                        line.spans.push(Span::raw(" ".repeat(pad)));
                    }
                    let bg = if is_selected {
                        theme.session_selection
                    } else {
                        theme.selection
                    };
                    line = line.style(Style::default().bg(bg));
                }
                slines.push(line);
            }
            if sscroll.has_more_below {
                let remaining = shelf_items.len() - sscroll.scroll_offset - sscroll.list_visible;
                slines.push(Line::from(Span::styled(
                    format!("  [{} more below]", remaining),
                    Style::default().fg(theme.dimmed),
                )));
            }
            frame.render_widget(Paragraph::new(slines), shelf_region);
        }

        // Render the search bar while typing and while a committed search is live, so
        // the query stays pinned at the bottom until Esc. The inverted cursor cell and
        // the terminal caret are only drawn while typing; a committed bar is static.
        if self.search_bar_visible() {
            let search_area = Rect {
                x: list_region.x,
                y: list_region.y + list_region.height.saturating_sub(1),
                width: list_region.width,
                height: 1,
            };

            let value = self.search_query.value();
            let text_style = Style::default().fg(theme.search);

            let mut spans = vec![Span::styled("/", text_style)];
            if self.search_active {
                // Split value into: before cursor, char at cursor, after cursor
                // and invert the cursor cell so the caret is visible.
                let cursor_pos = self.search_query.cursor();
                let cursor_style = Style::default().fg(theme.background).bg(theme.search);
                let before: String = value.chars().take(cursor_pos).collect();
                let cursor_char: String = value
                    .chars()
                    .nth(cursor_pos)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| " ".to_string());
                let after: String = value.chars().skip(cursor_pos + 1).collect();
                if !before.is_empty() {
                    spans.push(Span::styled(before, text_style));
                }
                spans.push(Span::styled(cursor_char, cursor_style));
                if !after.is_empty() {
                    spans.push(Span::styled(after, text_style));
                }
            } else if !value.is_empty() {
                // Committed: the query is static, no caret.
                spans.push(Span::styled(value.to_string(), text_style));
            }

            if !self.search_matches.is_empty() {
                let count_text = format!(
                    " [{}/{}]",
                    self.search_match_index + 1,
                    self.search_matches.len()
                );
                spans.push(Span::styled(count_text, Style::default().fg(theme.dimmed)));
            } else if !value.is_empty() {
                spans.push(Span::styled(" [0/0]", Style::default().fg(theme.dimmed)));
            }

            frame.render_widget(Paragraph::new(Line::from(spans)), search_area);
            if self.search_active && !self.has_overlay_above_search() {
                set_prefixed_input_cursor_position(frame, search_area, "/", &self.search_query);
            }
        }
        if !inner.is_empty() {
            self.painted_rows = Some(self.rows_paint());
        }
    }

    fn has_overlay_above_search(&self) -> bool {
        let serve_open = self.serve_view.is_some();

        self.show_help
            || self.new_dialog.is_some()
            || self.confirm_dialog.is_some()
            || self.unified_delete_dialog.is_some()
            || self.group_delete_options_dialog.is_some()
            || self.rename_dialog.is_some()
            || self.worktree_name_dialog.is_some()
            || self.sandbox_login_dialog.is_some()
            || self.mcp_login_dialog.is_some()
            || self.new_group_dialog.is_some()
            || self.repo_trust_dialog.is_some()
            || self.create_hook_failed.is_some()
            || self.extension_install_dialog.is_some()
            || self.hooks_install_dialog.is_some()
            || self.volume_ignores_glob_dialog.is_some()
            || self.welcome_dialog.is_some()
            || self.no_agents_dialog.is_some()
            || self.changelog_dialog.is_some()
            || self.tips_dialog.is_some()
            || self.info_dialog.is_some()
            || self.profile_picker_dialog.is_some()
            || self.group_picker_dialog.is_some()
            || self.sort_picker_dialog.is_some()
            || self.attach_project_dialog.is_some()
            || self.project_session_picker_dialog.is_some()
            || self.projects_dialog.is_some()
            || self.plugin_manager_dialog.is_some()
            || self.skills_manager_dialog.is_some()
            || self.command_palette.is_some()
            || self.send_message_dialog.is_some()
            || self.update_confirm_dialog.is_some()
            || serve_open
    }

    /// Reserve the pin gutter on every row while any session is pinned, so titles stay
    /// aligned and collapsing a group does not shift the list.
    pub(super) fn pin_gutter(&self) -> bool {
        self.instances.values().any(crate::session::is_live_pin)
    }

    #[cfg(test)]
    pub(super) fn render_item_line(
        &self,
        item: &Item,
        is_selected: bool,
        is_match: bool,
        theme: &Theme,
        list_width: u16,
        pin_gutter: bool,
    ) -> Line<'static> {
        let needs_you = self.needs_you_counts();
        self.render_list_line(
            item,
            is_selected,
            is_match,
            theme,
            list_width,
            pin_gutter,
            &needs_you,
        )
    }

    /// One list row, with `attention` counted once for the frame.
    #[allow(clippy::too_many_arguments)]
    fn render_list_line(
        &self,
        item: &Item,
        is_selected: bool,
        is_match: bool,
        theme: &Theme,
        list_width: u16,
        pin_gutter: bool,
        attention: &super::rows::NeedsYouCounts,
    ) -> Line<'static> {
        let indent = get_indent(item.depth());

        use std::borrow::Cow;

        let (icon, text, style): (&str, Cow<str>, Style) = match item {
            Item::Group {
                path,
                name,
                collapsed,
                session_count,
                archived_at,
                profile,
                ..
            } => {
                let icon = if *collapsed {
                    ICON_COLLAPSED
                } else {
                    ICON_EXPANDED
                };
                // Mark pinned project headers with a trailing pin glyph so an empty
                // pinned project reads as deliberate rather than stale. Project view
                // only; the registry lookup is keyed by the header label.
                let pinned = self.group_by == GroupByMode::Project
                    && !path.contains('/')
                    && !crate::session::is_synthetic_project_header(path)
                    && self.is_project_label_pinned(name);
                // Top-level shelf section headers get a leading type glyph so they read
                // as system shelves; project sub-folders under Archived keep the label.
                let section_glyph = if crate::session::is_trash_section_path(path) {
                    Some(ICON_TRASH_SECTION)
                } else if crate::session::is_archived_section_path(path) {
                    Some(ICON_ARCHIVED_SECTION)
                } else {
                    None
                };
                // While stopped sessions are hidden, a header that lost some reads `shown/total`.
                let total = (!self.group_totals.is_empty())
                    .then(|| self.group_totals.get(&(path.clone(), profile.clone())))
                    .flatten();
                let session_count = match total {
                    Some(total) if total > session_count => format!("{session_count}/{total}"),
                    _ => session_count.to_string(),
                };
                // Same path in several profiles: lead with the profile so truncation never hides it.
                let profile_tag = profile
                    .as_ref()
                    .filter(|p| {
                        self.group_trees
                            .iter()
                            .any(|(other, t)| other != *p && t.group_exists(path))
                    })
                    .map(|p| format!("[{p}] "))
                    .unwrap_or_default();
                let needs_you = if section_glyph.is_some()
                    || crate::session::is_within_archived_section(path)
                {
                    0
                } else {
                    attention.under(path, profile.as_deref(), self.group_by)
                };
                let session_count = if needs_you > 0 {
                    format!("{session_count}) \u{25cf}{needs_you}")
                } else {
                    format!("{session_count})")
                };
                let text = if let Some(glyph) = section_glyph {
                    Cow::Owned(format!("{} {} ({}", glyph, name, session_count))
                } else if pinned {
                    Cow::Owned(format!("{} ({} {}", name, session_count, ICON_PINNED))
                } else {
                    Cow::Owned(format!("{}{} ({}", profile_tag, name, session_count))
                };
                let mut style = Style::default().fg(theme.group).bold();
                // Shelf headers and their nested project sub-folders sit below the sort
                // divider, so their placement already reads as shelved; render them like
                // regular folder headers (theme.group + bold) so they read as clickable.
                if archived_at.is_some() {
                    // Archived user groups: italic + dim, still visible.
                    style = style
                        .add_modifier(ratatui::style::Modifier::ITALIC)
                        .add_modifier(ratatui::style::Modifier::DIM);
                }
                (icon, text, style)
            }
            // A provider that failed to refresh marks the row; its pane says why.
            Item::Suggested { total, failed } => (
                ICON_SUGGESTED,
                Cow::Owned(if *failed {
                    format!("Suggested ({total}) !")
                } else {
                    format!("Suggested ({total})")
                }),
                Style::default()
                    .fg(if *failed { theme.error } else { theme.group })
                    .bold(),
            ),
            Item::Session { id, .. } => {
                if let Some(inst) = self.get_instance(id) {
                    // Each view mode contributes only the live-state glyph and color for
                    // its own pane; the overlays on top belong to `decorate_row`.
                    let (seed, sunk) = match self.view_mode {
                        ViewMode::Structured => {
                            // Idle sessions decay from `fresh_idle` toward `idle`
                            // over `idle_decay_window`, with a slow `breathe` rattle
                            // inside the window to match the other attention-worthy
                            // states and cue colorblind or monochrome terminals.
                            let idle_age = inst.idle_age();
                            let is_fresh_idle =
                                matches!(idle_age, Some(age) if age < self.idle_decay_window);
                            // Dormant (idle-reaped, resumable) structured workers get
                            // their own glyph and dim amber, ahead of the raw status.
                            // Unread still wins below: an unseen finished turn is the
                            // more actionable signal, as in the web sidebar. See #2250.
                            let is_shown_dormant = inst.is_shown_dormant();
                            let mut icon = if is_shown_dormant {
                                ICON_DORMANT
                            } else {
                                match inst.status {
                                    Status::Running => spinner_running(&inst.created_at),
                                    Status::Waiting => spinner_waiting(&inst.created_at),
                                    Status::Idle if is_fresh_idle => {
                                        spinner_idle_fresh(&inst.created_at, inst.idle_entered_at)
                                    }
                                    Status::Idle => ICON_IDLE,
                                    Status::Unknown => ICON_UNKNOWN,
                                    Status::Stopped => ICON_STOPPED,
                                    Status::Error => ICON_ERROR,
                                    Status::Starting => spinner_starting(&inst.created_at),
                                    Status::Deleting => ICON_DELETING,
                                    Status::Creating => spinner_starting(&inst.created_at),
                                }
                            };
                            // Unread paints only on resting rows (Idle/Unknown); a
                            // live status keeps its own color and spinner. Sunk rows
                            // (archived/snoozed) never paint it, since the user
                            // dismissed them; the flag stays on disk and comes back on
                            // restore. Snooze is checked in every sort mode here, not
                            // just Attention, so a snoozed unread row still drops the
                            // dot (#2571).
                            let unread_resting = crate::session::unread_enabled()
                                && inst.is_unread()
                                && !inst.is_archived()
                                && !inst.is_ignored()
                                && !inst.is_snoozed()
                                && matches!(inst.status, Status::Idle | Status::Unknown);
                            let color = if is_shown_dormant && !unread_resting {
                                theme.dormant()
                            } else {
                                match inst.status {
                                    Status::Running => theme.running,
                                    Status::Waiting => theme.waiting,
                                    Status::Idle if unread_resting => theme.unread,
                                    Status::Idle => {
                                        theme.idle_color_at_age(idle_age, self.idle_decay_window)
                                    }
                                    Status::Unknown if unread_resting => theme.unread,
                                    Status::Unknown => theme.waiting,
                                    Status::Stopped => theme.dimmed,
                                    Status::Error => theme.error,
                                    Status::Starting => theme.dimmed,
                                    Status::Deleting => theme.waiting,
                                    Status::Creating => theme.accent,
                                }
                            };
                            let mut modifier = ratatui::style::Modifier::empty();
                            if unread_resting {
                                // Make unread unmistakable: solid dot plus bold on
                                // top of `theme.unread`; a color swap alone read as
                                // too subtle (#2088 review).
                                icon = ICON_UNREAD;
                                modifier = ratatui::style::Modifier::BOLD;
                            }
                            (
                                RowSeed {
                                    icon,
                                    color,
                                    modifier,
                                },
                                SunkRow::AgentStatus(agent_row_icon(inst)),
                            )
                        }
                        ViewMode::Terminal | ViewMode::Tool(_) => {
                            use crate::session::PanePresence;
                            let (icon, color) = match self.auxiliary_presence_for_view(inst) {
                                PanePresence::Alive => {
                                    (spinner_running(&inst.created_at), theme.terminal_active)
                                }
                                PanePresence::Dead => (ICON_STOPPED, theme.dimmed),
                                PanePresence::Absent => (ICON_IDLE, theme.dimmed),
                                PanePresence::Unknown => (ICON_UNKNOWN, theme.waiting),
                            };
                            (
                                RowSeed {
                                    icon,
                                    color,
                                    modifier: ratatui::style::Modifier::empty(),
                                },
                                SunkRow::Pane,
                            )
                        }
                    };
                    decorate_row(inst, seed, sunk, theme)
                } else {
                    (
                        "?",
                        Cow::Owned(id.clone()),
                        Style::default().fg(theme.dimmed),
                    )
                }
            }
        };

        let mut line_spans = Vec::with_capacity(6);
        if pin_gutter {
            let pinned = matches!(item, Item::Session { id, .. }
                if self.get_instance(id).is_some_and(crate::session::is_live_pin));
            line_spans.push(if pinned {
                let pin_style = Style::default().fg(theme.accent);
                Span::styled(
                    format!("{ICON_PINNED} "),
                    if is_selected {
                        selected_row_style(pin_style, theme)
                    } else {
                        pin_style
                    },
                )
            } else {
                Span::raw("  ")
            });
        }
        line_spans.push(Span::raw(indent));
        // A search match highlights with weight only: recoloring to `theme.search` (amber
        // in most themes) turned a running match's spinner amber and read as "waiting"
        // (#3038 follow-up). Bolding the spinner and title keeps status honest.
        let mut icon_style = style;
        let mut text_style = if is_selected {
            selected_row_style(style, theme)
        } else {
            style
        };
        if is_match {
            icon_style = icon_style.add_modifier(ratatui::style::Modifier::BOLD);
            text_style = text_style.add_modifier(ratatui::style::Modifier::BOLD);
        }
        line_spans.push(Span::styled(format!("{} ", icon), icon_style));
        let inst = match item {
            Item::Session { id, .. } => self.get_instance(id).map(|inst| (id, inst)),
            _ => None,
        };
        let leads_title = matches!(self.row_tag_mode, RowTagMode::Auto | RowTagMode::Profile);
        let mut tag_span = inst
            .and_then(|(_, inst)| {
                compute_row_tag(
                    inst,
                    self.row_tag_mode,
                    self.active_profile.is_none(),
                    self.one_letter_profile_tags,
                )
            })
            .map(|tag| {
                let tag_style = Style::default().fg(if self.row_tag_mode == RowTagMode::Branch {
                    theme.branch
                } else {
                    theme.dimmed
                });
                let (before, after) = if leads_title { ("", " ") } else { ("  ", "") };
                Span::styled(
                    format!("{before}{}{after}", tag.rendered()),
                    if is_selected {
                        selected_row_style(tag_style, theme)
                    } else {
                        tag_style
                    },
                )
            });
        if leads_title {
            line_spans.extend(tag_span.take());
        }
        let prefix_width: usize = line_spans.iter().map(|s| rendered_width(&s.content)).sum();
        let room = (list_width as usize).saturating_sub(prefix_width);
        let text_width = rendered_width(&text);

        let Some((id, inst)) = inst else {
            line_spans.push(Span::styled(truncate_to_width(&text, room), text_style));
            return Line::from(line_spans);
        };

        let show_structured = inst.is_structured() && self.show_structured_badge;
        let badge_text: Option<&'static str> =
            if self.view_mode == ViewMode::Terminal && inst.is_sandboxed() {
                Some(match self.get_terminal_mode(id) {
                    TerminalMode::Container => " [container]",
                    TerminalMode::Host => " [host]",
                })
            } else if show_structured {
                Some(" [structured]")
            } else {
                None
            };
        // Agent view only: Terminal view already shows the terminal's state in the icon.
        let terminal_badge = (self.view_mode == ViewMode::Structured
            && self.paired_terminal_running_for_display(inst))
        .then(|| format!(" {ICON_TERMINAL}"));
        // Its on_create hooks were skipped at creation, so their setup never ran.
        let setup_badge = inst.created_without_setup.then_some(" [no setup]");
        let badge_width = badge_text.map_or(0, |s| s.len())
            + terminal_badge.as_ref().map_or(0, |s| s.len())
            + setup_badge.map_or(0, |s| s.len());
        let age = if self.show_activity_age {
            row_age(inst)
        } else {
            String::new()
        };
        let statuses: Vec<_> =
            crate::tui::plugin_ui::session_row_statuses(&self.plugin_ui.snapshot, id).collect();
        let mut slot_width = if self.show_activity_age && (!age.is_empty() || !statuses.is_empty())
        {
            LAST_ACTIVITY_SLOT
        } else {
            0
        };

        let tag_width = tag_span
            .as_ref()
            .map_or(0, |span| rendered_width(&span.content));
        let mut fixed_trailing = slot_width + badge_width + LAST_ACTIVITY_RIGHT_MARGIN;
        let status_budget = room
            .saturating_sub(tag_width + fixed_trailing + text_width.min(MIN_TITLE_CELLS))
            .min(MAX_PLUGIN_STATUS_WIDTH);
        let mut plugin_status_plan = plan_plugin_statuses(statuses.iter().copied(), status_budget);
        if plugin_status_plan.width == 0 && age.is_empty() && slot_width > 0 {
            slot_width = 0;
            fixed_trailing = badge_width + LAST_ACTIVITY_RIGHT_MARGIN;
            let budget = room
                .saturating_sub(tag_width + fixed_trailing + text_width.min(MIN_TITLE_CELLS))
                .min(MAX_PLUGIN_STATUS_WIDTH);
            plugin_status_plan = plan_plugin_statuses(statuses.iter().copied(), budget);
        }
        let plugin_status_width = plugin_status_plan.width;

        let (title_width, keep_tag) = if plugin_status_width > 0 {
            (
                text_width
                    .min(room.saturating_sub(tag_width + fixed_trailing + plugin_status_width)),
                true,
            )
        } else {
            title_width_for_column(text_width, room, tag_width, fixed_trailing)
        };
        line_spans.push(Span::styled(
            truncate_to_width(&text, title_width),
            text_style,
        ));
        line_spans.extend(tag_span.filter(|_| keep_tag));

        let used_width: usize = line_spans.iter().map(|s| rendered_width(&s.content)).sum();
        let column_pad = activity_column_padding(
            used_width + plugin_status_width,
            list_width,
            slot_width,
            badge_width,
        );
        let column_fits = column_pad.is_some();
        if let Some(pad_len) = column_pad.filter(|&p| p > 0) {
            line_spans.push(Span::raw(" ".repeat(pad_len)));
        }

        if let Some(badge) = terminal_badge {
            let badge_style = Style::default().fg(theme.terminal_active);
            line_spans.push(Span::styled(
                badge,
                if is_selected {
                    selected_row_style(badge_style, theme)
                } else {
                    badge_style
                },
            ));
        }
        if let Some(badge) = setup_badge {
            let badge_style = Style::default().fg(theme.dimmed);
            line_spans.push(Span::styled(
                badge,
                if is_selected {
                    selected_row_style(badge_style, theme)
                } else {
                    badge_style
                },
            ));
        }
        if let Some(badge) = badge_text {
            let badge_style = Style::default().fg(theme.sandbox);
            line_spans.push(Span::styled(
                badge,
                if is_selected {
                    selected_row_style(badge_style, theme)
                } else {
                    badge_style
                },
            ));
        }
        for status in plugin_status_plan.iter() {
            line_spans.push(Span::raw(" ".repeat(status.separator)));
            let status_style = crate::tui::plugin_ui::tone_style(status.tone, theme);
            let mut text = truncate_to_width(status.text, status.width);
            text.extend(std::iter::repeat_n(
                ' ',
                status.width.saturating_sub(rendered_width(&text)),
            ));
            line_spans.push(Span::styled(
                text,
                if is_selected {
                    selected_row_style(status_style, theme)
                } else {
                    status_style
                },
            ));
        }
        if column_fits && slot_width > 0 {
            let padded = format!("{:>width$}", age, width = LAST_ACTIVITY_SLOT);
            let activity_style = Style::default().fg(theme.dimmed);
            line_spans.push(Span::styled(
                padded,
                if is_selected {
                    selected_row_style(activity_style, theme)
                } else {
                    activity_style
                },
            ));
        }
        if column_fits {
            let trailing_margin: String =
                std::iter::repeat_n(' ', LAST_ACTIVITY_RIGHT_MARGIN).collect();
            line_spans.push(Span::raw(trailing_margin));
        }

        Line::from(line_spans)
    }

    /// Keep the live-send tmux pane sized to the preview's visible output area.
    ///
    /// No-op unless live-send targets `target`: without the gate, viewing the Agent pane
    /// while live on Terminal would resize the terminal pane (the worker is bound to it)
    /// to Agent-view dimensions. Deduped against `live_send_last_resize` (shared, since
    /// one target is live at a time) so it fires only on live entry or a preview resize.
    /// Each `refresh_*_cache_if_needed` calls it with its own target.
    fn resize_live_pane_if_target(
        &mut self,
        target: live_send::LiveSendTarget,
        width: u16,
        height: u16,
    ) {
        let targets_this_pane = self.live_send.as_ref().is_some_and(|s| s.target == target);
        if !targets_this_pane || width == 0 || height == 0 {
            return;
        }
        let now = Instant::now();
        let resize_failed = self
            .live_send_worker
            .as_ref()
            .is_some_and(live_send::LiveSendWorker::take_resize_failed);
        if live_resize_retry_due(&mut self.live_send_resize_retry_at, resize_failed, now) {
            self.live_send_last_resize = None;
        }
        let next = (width, height);
        if self.live_send_last_resize != Some(next) {
            if let Some(worker) = &self.live_send_worker {
                worker.resize(width, height);
                self.live_send_resize_retry_at = None;
            }
            self.live_send_last_resize = Some(next);
        }
    }

    pub(super) fn is_sidebar_item_selected(&self, item: &Item, index: usize) -> bool {
        // A reload can hide the live row while the cursor falls onto a peer.
        match (&self.live_send, &self.selected_session, item) {
            (Some(_), Some(selected), Item::Session { id, .. }) => id == selected,
            (Some(_), Some(_), _) => false,
            _ => index == self.cursor,
        }
    }

    /// The tmux session name backing the pane the preview shows, from the selection and
    /// view mode (and, for Terminal, the host/container sub-mode). Live-send pins the
    /// pane captured at entry. Drives `sync_preview_capture_worker`.
    pub(super) fn displayed_pane_tmux_name(&self) -> Option<String> {
        if let Some(state) = &self.live_send {
            return Some(state.tmux_name.clone());
        }
        let id = self.selected_session.as_ref()?;
        let inst = self.get_instance(id)?;
        let name = match &self.view_mode {
            ViewMode::Structured => {
                crate::tmux::Session::resolve_name_for_display(&inst.id, &inst.title)
            }
            ViewMode::Terminal => {
                let mode = self.effective_terminal_mode(id);
                match mode {
                    TerminalMode::Host => crate::tmux::TerminalSession::resolve_name_for_display(
                        &inst.id,
                        &inst.title,
                    ),
                    TerminalMode::Container => {
                        crate::tmux::ContainerTerminalSession::resolve_name_for_display(
                            &inst.id,
                            &inst.title,
                        )
                    }
                }
            }
            ViewMode::Tool(tool) => {
                crate::tmux::ToolSession::for_display(&inst.id, &inst.title, tool)
                    .session_name()
                    .to_string()
            }
        };
        Some(name)
    }

    /// Whether the preview splits into agent and paired terminal: only for a live
    /// tmux-backed agent in Agent or Terminal view, where `view_mode` names the focused
    /// half. A gone agent pane falls back to the single preview and its placeholder.
    pub(super) fn split_terminal_applies(&self) -> bool {
        if !self.split_terminal || matches!(self.view_mode, ViewMode::Tool(_)) {
            return false;
        }
        self.selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|inst| {
                !inst.is_structured()
                    && !inst.is_archived()
                    && !inst.is_trashed()
                    && !matches!(inst.status, Status::Creating | Status::Deleting)
                    && crate::tmux::session_exists_for_display(
                        &crate::tmux::Session::resolve_name_for_display(&inst.id, &inst.title),
                    )
            })
    }

    /// The pane behind the split half that is not focused. `None` for a terminal that is
    /// not running, so no worker polls a missing session.
    fn split_passive_tmux_name(&self) -> Option<String> {
        let id = self.selected_session.as_ref()?;
        let inst = self.get_instance(id)?;
        if matches!(self.view_mode, ViewMode::Terminal) {
            return Some(crate::tmux::Session::resolve_name_for_display(
                &inst.id,
                &inst.title,
            ));
        }
        if !self.paired_terminal_running_for_display(inst) {
            return None;
        }
        Some(match self.effective_terminal_mode(id) {
            TerminalMode::Host => {
                crate::tmux::TerminalSession::resolve_name_for_display(&inst.id, &inst.title)
            }
            TerminalMode::Container => {
                crate::tmux::ContainerTerminalSession::resolve_name_for_display(
                    &inst.id,
                    &inst.title,
                )
            }
        })
    }

    /// Point the split worker at the passive half's pane, or drop it when there is none.
    /// Passive capture is observer-only: idle cadence, plain `capture-pane`, never a
    /// resize, since the terminal is shared with the web dashboard.
    fn sync_split_capture_worker(&mut self, desired: Option<String>) {
        let Some(target) = desired else {
            self.split_capture_worker = None;
            self.split_capture_target = None;
            return;
        };
        let forward_empty = !matches!(self.view_mode, ViewMode::Terminal);
        let worker = self.split_capture_worker.get_or_insert_with(|| {
            let worker = live_send::LiveCaptureWorker::spawn(self.preview_wake.clone());
            worker.set_vt_enabled(false);
            worker
        });
        if self.split_capture_target.as_deref() != Some(target.as_str()) {
            worker.set_target(target.clone());
            self.split_capture_target = Some(target);
        }
        worker.set_forward_empty(forward_empty);
    }

    /// Paint the unfocused split half and its divider. Touches no preview geometry, so
    /// mouse, scroll and selection keep describing the focused half.
    fn render_split_passive_half(
        &mut self,
        frame: &mut Frame,
        split: &SplitRects,
        compact: bool,
        theme: &Theme,
    ) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.terminal_border))
                .title(" Terminal ")
                .title_style(Style::default().fg(theme.terminal_border)),
            split.divider,
        );
        let terminal_focused = matches!(self.view_mode, ViewMode::Terminal);
        let rect = if terminal_focused {
            split.agent
        } else {
            split.terminal
        };
        if !terminal_focused
            && !self
                .get_instance(&id)
                .is_some_and(|inst| self.paired_terminal_running_for_display(inst))
        {
            let key = self.key_label(ActionId::AttachTerminal);
            // Live mode forwards the attach key to the agent; only the leader reaches the swap.
            let how = match self.live_send.as_ref().map(|state| state.leader) {
                Some(Some(leader)) => {
                    Some(format!("Press {} then t", live_send::display_chord(leader)))
                }
                _ if key.is_empty() => None,
                Some(None) => Some(format!("Exit live mode, then press {key}")),
                None => Some(format!("Press {key}")),
            };
            let text = match how {
                Some(how) => format!("No terminal running. {how} to start one."),
                None => "No terminal running.".to_string(),
            };
            frame.render_widget(
                Paragraph::new(text)
                    .style(Style::default().fg(theme.dimmed))
                    .alignment(Alignment::Center),
                rect,
            );
            return;
        }
        let container = self.effective_terminal_mode(&id) == TerminalMode::Container;
        let select: fn(&mut Self) -> &mut super::PreviewCache = match (terminal_focused, container)
        {
            (true, _) => |s| &mut s.preview_cache,
            (false, true) => |s| &mut s.container_terminal_preview_cache,
            (false, false) => |s| &mut s.terminal_preview_cache,
        };
        let Some(info_height) = self.get_instance(&id).map(|inst| {
            if terminal_focused {
                preview::agent_info_height(inst)
            } else {
                preview::terminal_info_height(inst)
            }
        }) else {
            return;
        };
        let output = preview::PreviewLayout::compute(rect, compact, false, info_height).output;
        self.apply_split_capture(output.width, output.height, select);
        select(self).ensure_parsed();
        let cache = match (terminal_focused, container) {
            (true, _) => &self.preview_cache,
            (false, true) => &self.container_terminal_preview_cache,
            (false, false) => &self.terminal_preview_cache,
        };
        let Some(inst) = self.get_instance(&id) else {
            return;
        };
        let parsed_lines = cache
            .parsed_text
            .as_ref()
            .map_or(0, |text| text.lines.len());
        let scroll_offset =
            passive_capture_scroll_offset(parsed_lines, output.height as usize, cache.cursor);
        let cached = CachedPreview::new(cache.parsed_text.as_ref(), cache.is_pending_for(&id));
        if terminal_focused {
            Preview::render_with_cache(
                frame,
                rect,
                inst,
                cached,
                scroll_offset,
                theme,
                self.idle_decay_window,
                compact,
                false,
            );
        } else {
            Preview::render_terminal_preview(
                frame,
                rect,
                inst,
                self.auxiliary_presence_for_view(inst),
                cached,
                scroll_offset,
                theme,
                compact,
                false,
                &super::bindings::label(ActionId::Activate, self.strict_hotkeys),
            );
        }
        frame.buffer_mut().set_style(
            rect,
            Style::default().add_modifier(ratatui::style::Modifier::DIM),
        );
    }

    /// Apply the split worker's newest frame to the passive half's cache. No scroll or
    /// freeze handling: the passive half always shows the live edge.
    fn apply_split_capture(
        &mut self,
        width: u16,
        height: u16,
        select: fn(&mut Self) -> &mut super::PreviewCache,
    ) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        {
            let cache = select(self);
            if cache.session_id.as_deref() != Some(id.as_str()) && !cache.content.is_empty() {
                *cache = super::PreviewCache::default();
            }
        }
        let Some(worker) = self.split_capture_worker.as_ref() else {
            return;
        };
        worker.set_capture_lines(capture_lines_for(height, 0));
        let Some(frame) = worker.take_latest() else {
            return;
        };
        if !worker.frame_is_current(&frame) {
            return;
        }
        if frame.content.is_empty() && !worker.should_forward_empty() {
            worker.restore_latest(frame);
            return;
        }
        select(self).store_capture(
            frame.content,
            id,
            frame.target,
            frame.generation,
            (width, height),
            frame.cursor,
        );
    }

    /// Observe worker progress without relying on changed-frame publication. A stalled
    /// worker is replaced only after its tmux operation deadline and grace, so a slow but
    /// legitimate sample is never overlapped.
    fn preview_worker_stalled_at(&mut self, now: std::time::Instant) -> bool {
        let Some(worker) = self.preview_capture_worker.as_ref() else {
            self.preview_worker_pulse = None;
            return false;
        };
        let (stalled, observation) =
            worker_stalled_step(worker.cycles(), self.preview_worker_pulse, now);
        self.preview_worker_pulse = observation;
        stalled
    }
    /// Whether the preview of `target` may read through the VT pipe. Shell terminals and
    /// a pane another surface took over use capture-pane; the latter lets the new owner
    /// arm the pipe, which this process's lease would otherwise hold.
    pub(super) fn preview_vt_enabled(&self, target: Option<&str>) -> bool {
        self.vt_live_enabled
            && !matches!(self.view_mode, ViewMode::Terminal)
            && self
                .live_takeover
                .as_ref()
                .is_none_or(|taken| Some(taken.tmux_name.as_str()) != target)
    }

    /// Point the capture worker at `desired` (the displayed pane's tmux session) and
    /// retune its cadence for live-send vs idle. One long-lived worker is spawned lazily
    /// and retargeted in place; an empty target idles it. Idempotent and cheap when the
    /// target is unchanged, so render calls it every frame.
    pub(super) fn sync_preview_capture_worker(&mut self, desired: Option<String>) {
        if self.preview_capture_target != desired {
            self.preview_explicit_tail = false;
        }
        if desired.is_some() && self.preview_worker_stalled_at(std::time::Instant::now()) {
            self.preview_capture_worker = None;
            self.preview_capture_target = None;
            self.preview_worker_pulse = None;
        }
        // Don't spawn the worker until there's actually something to show.
        if desired.is_none() && self.preview_capture_worker.is_none() {
            self.preview_capture_target = None;
            return;
        }
        if self.preview_capture_worker.is_none() {
            let worker = live_send::LiveCaptureWorker::spawn(self.preview_wake.clone());
            // Shell terminals use capture-pane's authoritative snapshot: their prompt
            // repaint can expose a PROMPT_EOL_MARK to a pipe-pane seed, producing a false
            // frame before the grid reconciles. Slower, but no seed handoff.
            worker.set_vt_enabled(self.preview_vt_enabled(desired.as_deref()));
            worker.set_clipboard_capture_enabled(self.agent_clipboard_forward);
            self.preview_capture_worker = Some(worker);
        }
        if let Some(worker) = self.preview_capture_worker.as_ref() {
            worker.set_native_input_lease(self.session_feed.native_input_lease());
        }
        if self.preview_capture_target != desired {
            if let Some(worker) = self.preview_capture_worker.as_ref() {
                worker.set_target(desired.clone().unwrap_or_default());
            }
            let terminal_mode = if matches!(&self.view_mode, ViewMode::Terminal) {
                self.selected_session
                    .as_ref()
                    .and_then(|id| self.get_instance(id).map(|inst| (id, inst)))
                    .map(|(id, inst)| {
                        if inst.is_sandboxed() {
                            self.get_terminal_mode(id)
                        } else {
                            TerminalMode::Host
                        }
                    })
                    .unwrap_or(TerminalMode::Host)
            } else {
                TerminalMode::Host
            };
            let cache = match &self.view_mode {
                ViewMode::Structured => &mut self.preview_cache,
                ViewMode::Tool(_) => &mut self.tool_preview_cache,
                ViewMode::Terminal => match terminal_mode {
                    TerminalMode::Container => &mut self.container_terminal_preview_cache,
                    TerminalMode::Host => &mut self.terminal_preview_cache,
                },
            };
            if cache.capture_target.as_deref() != desired.as_deref() {
                *cache = super::PreviewCache::default();
            } else {
                cache.cursor = None;
            }
            self.preview_capture_target = desired;
            // A new target starts a fresh heartbeat window; progress from the
            // previous pane must not mask a stall on this one.
            self.preview_worker_pulse = None;
            // New pane under the pointer: drop the hover dedup cell so a
            // stationary pointer still reports its cell to the new agent.
            self.hover_forward_cell = None;
            self.mouse_forward_btn = None;
        }
        // Fast cadence only when the displayed pane is the live-send target; a preview
        // of some other pane stays on the idle interval instead of forking every 25ms.
        let live = self
            .live_send
            .as_ref()
            .is_some_and(|s| self.preview_capture_target.as_deref() == Some(s.tmux_name.as_str()));
        // Terminal / container panes forward empty captures so a cleared shell drops its
        // stale text; agent / tool panes preserve the last-good frame (the #1501 kill
        // switch). The policy follows the displayed pane, not the live-send target.
        let forward_empty = matches!(self.view_mode, ViewMode::Terminal);
        if let Some(worker) = self.preview_capture_worker.as_ref() {
            worker.set_live(live);
            worker.set_forward_empty(forward_empty);
            worker.set_vt_enabled(self.preview_vt_enabled(self.preview_capture_target.as_deref()));
            worker.set_clipboard_capture_enabled(self.agent_clipboard_forward);
        }
    }

    /// Apply the capture worker's newest frame to `select`'s cache. The worker is the
    /// only capture source: with nothing new (cold start, retarget, unchanged pane) the
    /// cache keeps its last-good content and this returns without writing, so paint never
    /// forks a capture. The frame is consumed atomically, so content, cursor, line budget
    /// and target generation cannot be split across a retarget.
    fn apply_worker_capture(
        &mut self,
        width: u16,
        height: u16,
        select: fn(&mut Self) -> &mut super::PreviewCache,
    ) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        // Drop a cache documenting a different pane than the one displayed: only worker
        // frames write the cache, so a quiet or dead new target would otherwise keep
        // painting the previous instance's bytes forever.
        {
            let cache = select(self);
            if cache.session_id.as_deref() != Some(id.as_str()) && !cache.content.is_empty() {
                *cache = super::PreviewCache::default();
            }
        }
        let scroll_offset = self.preview_scroll_offset;
        let frozen = self.preview_is_frozen();
        let capture_lines = capture_lines_for(height, scroll_offset);
        // Whether the HELD snapshot covers the current read. Computed before
        // the worker borrow so the cache stays reachable through `select`.
        let visible_rows = self.preview_visible_rows;
        let held_covers = {
            let cache = select(self);
            visible_rows.saturating_add(scroll_offset as usize) <= cache.captured_lines
        };
        let Some(worker) = self.preview_capture_worker.as_ref() else {
            return;
        };
        // Publish the budget before the frozen gate: `capture_lines_for`'s reading-depth
        // branch exists for frozen scrollback reads, so the worker must see it even
        // though no frame applies yet.
        worker.set_capture_lines(capture_lines);
        let Some(frame) = worker.take_latest() else {
            return;
        };
        // A frame captured before the last retarget must never land under the new view
        // (the worker re-checks too; this closes the race from the consumer side).
        if !worker.frame_is_current(&frame) {
            return;
        }
        // Empty-frame policy may change while the worker blocks in tmux, so revalidate
        // on the paint thread: a frame captured outside live-send must not blank an
        // agent/tool pane if live-send began before the capture returned (#1501).
        if frame.content.is_empty() && !worker.should_forward_empty() {
            worker.restore_latest(frame);
            return;
        }
        if frozen {
            // While frozen, a routine fresh frame would shift the held content out from
            // under the reader, so apply only when the held snapshot cannot cover the read
            // and this frame extends coverage, or was captured at the full budget and
            // still falls short (the pane ends there). Anything else goes back into the
            // mailbox: the worker's dedup would never republish it, and it is exactly what
            // the preview must show once unfrozen.
            let incoming_lines = frame.content.lines().count();
            let grows = !held_covers
                && (!scroll_exceeds_cache(incoming_lines, height, scroll_offset)
                    || (frame.budget >= capture_lines && incoming_lines > 0));
            if !grows {
                worker.restore_latest(frame);
                return;
            }
        }
        // All reject/restore paths are complete. Move the owned mailbox frame
        // into the cache without copying its content.
        let frame_budget = frame.budget;
        let content_is_empty = frame.content.is_empty();
        let captured_lines = select(self).store_capture(
            frame.content,
            id,
            frame.target,
            frame.generation,
            (width, height),
            frame.cursor,
        );

        // An empty frame always applies: terminal / container panes forward empties so a
        // cleared shell drops its stale text, and there is no offset to clamp anyway.
        //
        // Otherwise `set_capture_lines` is async, so this frame may carry a capture made
        // under a smaller budget. If it doesn't cover the requested window, skip the clamp
        // (it would snap the preview toward the live edge); the worker republishes at the
        // new budget. An exhausted capture, short because the pane holds no more, is not
        // undersized: apply it so scroll state tracks the real pane.
        if !content_is_empty
            && scroll_exceeds_cache(captured_lines, height, scroll_offset)
            && !capture_is_exhausted(captured_lines, frame_budget)
        {
            return;
        }
        self.preview_scroll_offset =
            clamp_scroll_to_capture(scroll_offset, captured_lines, self.preview_visible_rows);
    }

    /// Whether the preview holds its snapshot instead of following live output; the
    /// decision lives in [`preview_frozen`] so it is unit-tested without a `HomeView`.
    fn preview_is_frozen(&self) -> bool {
        preview_frozen(self.preview_scroll_offset, self.preview_selection.is_some())
    }

    /// Adopt passive-resize completions into the per-session bookkeeping. Applied
    /// geometry becomes the synced dedup (and clears the live-send dedup when the resize
    /// raced live entry, see `passive_resize_invalidates_live_geometry`); declined
    /// geometry is parked until the wanted geometry changes.
    fn adopt_passive_resize_completions(&mut self) {
        for done in crate::tmux::take_passive_resize_dones() {
            self.passive_pane_queued.remove(&done.session_id);
            let Some(window_rows) = done.applied_window_rows else {
                self.passive_pane_declined.insert(
                    done.session_id,
                    ((done.cols, done.rows), std::time::Instant::now()),
                );
                continue;
            };
            let invalidates_live = passive_resize_invalidates_live_geometry(
                self.live_send.as_ref().map(|live| &live.target),
                self.selected_session.as_deref(),
                &done.session_id,
            );
            self.passive_pane_declined.remove(&done.session_id);
            self.passive_pane_synced.insert(
                done.session_id.clone(),
                super::PassiveSynced {
                    cols: done.cols,
                    rows: done.rows,
                    window_rows,
                    adopted_at: std::time::Instant::now(),
                },
            );
            if self.preview_pane_pending.as_ref() == Some(&(done.session_id, done.cols, done.rows))
            {
                self.preview_pane_pending = None;
            }
            if invalidates_live {
                self.live_send_last_resize = None;
                self.live_send_resize_retry_at = None;
            }
        }
    }

    /// Drop synced entries contradicted by a newer pane snapshot: an external attach or
    /// the web live view resized the window after we set it, and trusting the entry would
    /// leave the preview clipped with no self-recovery.
    fn invalidate_externally_resized_panes(&mut self) {
        let stale: Vec<String> = self
            .passive_pane_synced
            .iter()
            .filter(|(id, synced)| {
                let Some(inst) = self.get_instance(id) else {
                    return false;
                };
                let name = crate::tmux::Session::resolve_name_for_display(id, &inst.title);
                match crate::tmux::observed_window_size_from_cache(&name) {
                    Some((observed, at)) => passive_synced_contradicted(synced, observed, at),
                    None => false,
                }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.passive_pane_synced.remove(&id);
        }
    }

    /// Keep every open session's detached agent pane pre-sized to the preview rect it
    /// would be shown at, so selecting a row or entering live view lands on an already
    /// correct pane. `exclude` is the session whose per-frame sync owns its geometry;
    /// the live-send session is skipped because its worker owns the pane.
    ///
    /// The per-session target is `PreviewLayout::compute` over the shared preview rect and
    /// that instance's header height, the same split the renderer uses. Work runs on the
    /// passive-resize worker under its detached/no-owner guard. Two debounces bound the
    /// SIGWINCH cost: two consecutive refreshes must want the same fleet geometry, and a
    /// declined geometry waits for a change or [`PASSIVE_DECLINE_RETRY`].
    ///
    /// Single-TUI only: with two TUIs alive each would read the other's fleet resizes as
    /// external and re-assert its own, oscillating every pane. The presence count behind
    /// the "N watching" indicator gates the fleet pass and the invalidation; the
    /// selected-session sync stays on.
    pub(super) fn reconcile_passive_fleet(
        &mut self,
        inner: Rect,
        compact: bool,
        show_info: bool,
        exclude: Option<&str>,
    ) {
        self.adopt_passive_resize_completions();
        if self.active_tui_count > 1 {
            return;
        }
        self.invalidate_externally_resized_panes();
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // The excluded and live sessions are skipped at the firing loop, not while
        // building `wants`: the armed epoch key must be pure geometry, or moving the
        // selection would re-arm the fleet and retry every declined session.
        let mut wants: Vec<(String, u16, u16)> = Vec::new();
        for (id, inst) in &self.instances {
            if inst.is_archived() || inst.is_trashed() || inst.is_structured() {
                continue;
            }
            if !matches!(
                inst.status,
                Status::Running | Status::Waiting | Status::Idle
            ) {
                continue;
            }
            let output = preview::PreviewLayout::compute(
                inner,
                compact,
                show_info,
                preview::agent_info_height(inst),
            )
            .output;
            if output.width == 0 || output.height == 0 {
                continue;
            }
            wants.push((id.clone(), output.width, output.height));
        }
        // Order-independent epoch key: `self.instances` is rebuilt from a HashMap on
        // reload, so an order-only shuffle must not read as new geometry and clear the
        // declines early. Sorting also makes the firing order deterministic.
        wants.sort_unstable();
        if self.passive_fleet_armed.as_ref() != Some(&wants) {
            // First sighting of this fleet geometry: arm it, let declined sessions retry
            // under the new epoch, and nudge the event loop so the confirming refresh
            // isn't left to an idle heartbeat. Queued entries drop too: the worker's
            // tickets suppress re-queueing work that is truly in flight, while an entry
            // orphaned by a lost completion would otherwise pin its session there.
            self.passive_fleet_armed = Some(wants);
            self.passive_pane_declined.clear();
            self.passive_pane_queued.clear();
            // Prune synced entries for sessions that no longer exist so the
            // map cannot grow without bound as sessions come and go.
            let instances = &self.instances;
            self.passive_pane_synced
                .retain(|id, _| instances.contains_key(id));
            self.preview_wake.notify_one();
            return;
        }
        let live_session = self.live_send.as_ref().map(|live| live.session_id.clone());
        let selected = self.selected_session.clone();
        for (id, cols, rows) in wants {
            if Some(id.as_str()) == exclude || Some(id.as_str()) == live_session.as_deref() {
                continue;
            }
            let want = (cols, rows);
            let synced = self.passive_pane_synced.get(&id).map(|s| (s.cols, s.rows));
            // An expired decline reads as absent so the session is retried
            // once its blocking attach or size owner may have gone away.
            let declined = self
                .passive_pane_declined
                .get(&id)
                .filter(|(_, at)| at.elapsed() < PASSIVE_DECLINE_RETRY)
                .map(|(geometry, _)| *geometry);
            match fleet_passive_step(
                want,
                synced,
                declined,
                self.passive_pane_queued.get(&id).copied(),
            ) {
                FleetPassiveStep::Skip => {}
                FleetPassiveStep::Queue => {
                    let Some(inst) = self.get_instance(&id) else {
                        continue;
                    };
                    crate::tmux::queue_passive_resize(crate::tmux::PassiveResizeIntent {
                        session_id: id.clone(),
                        session_name: crate::tmux::Session::resolve_name_for_display(
                            &id,
                            &inst.title,
                        ),
                        cols,
                        rows,
                        // The viewed session jumps the queue (selected here in
                        // Terminal/Tool view; Structured goes through
                        // `refresh_preview_cache_if_needed`).
                        priority: selected.as_deref() == Some(id.as_str()),
                    });
                    self.passive_pane_queued.insert(id, want);
                }
            }
        }
    }

    pub(super) fn refresh_preview_cache_if_needed(&mut self, width: u16, height: u16) {
        // Drain disabled forwarding too, so an old agent copy cannot overwrite a later request.
        // The application clipboard executor serializes output with terminal frames.
        if let Some(text) = self
            .preview_capture_worker
            .as_ref()
            .and_then(|worker| worker.take_agent_clipboard())
        {
            if self.agent_clipboard_forward {
                let message = crate::tui::clipboard::copy_to_clipboard(&text);
                self.flash_status(message);
            }
        }
        // LiveCaptureWorker is the only capture source and runs off paint, so the
        // preview_apply_us metric covers moving the newest frame into the cache, not tmux
        // capture latency.
        let in_live = self.live_send.is_some();
        // Passive completions were adopted by `reconcile_passive_fleet` earlier this
        // frame, so the live-dedup invalidation for a resize that raced live entry is
        // already in place for the sizing below.
        self.resize_live_pane_if_target(live_send::LiveSendTarget::Agent, width, height);
        // Outside live-send nothing keeps the agent's pane sized to the preview: a
        // full-screen agent stays at the size of whatever terminal it was last attached
        // from, so the bottom-anchored capture clips its top rows. Resize the detached
        // pane to the output geometry for a WYSIWYG preview, deduped per (session, w, h)
        // so the 250ms poll doesn't SIGWINCH-storm the agent. The dedup is invalidated on
        // attach and on live enter/exit, where the real window size changes.
        if !in_live && width > 0 && height > 0 {
            if let Some(id) = self.selected_session.clone() {
                let want = (id, width, height);
                let synced = self
                    .passive_pane_synced
                    .get(&want.0)
                    .map(|s| (want.0.clone(), s.cols, s.rows));
                match passive_resize_step(
                    &want,
                    synced.as_ref(),
                    self.preview_pane_pending.as_ref(),
                ) {
                    PassiveResizeStep::InSync => {
                        crate::tmux::cancel_pending_passive_resize(&want.0);
                        self.passive_pane_queued.remove(&want.0);
                        self.preview_pane_pending = None;
                    }
                    PassiveResizeStep::Arm => {
                        self.preview_pane_pending = Some(want);
                        // Nudge the event loop so the confirming refresh isn't left to
                        // the next natural wake: an idle home view can go ~5s between
                        // draws, and the debounce would hold a real resize that long. On
                        // the nudged frame a genuine change fires and a one-frame toast
                        // transient lands back InSync without touching tmux.
                        self.preview_wake.notify_one();
                    }
                    PassiveResizeStep::Fire => {
                        // The tmux work runs on the resize worker, never paint, and
                        // re-runs the attach, size-owner and existence gates. The pending
                        // slot stays armed until completion adopts the dedup, so a session
                        // that does not exist yet retries once started.
                        if let Some(inst) = self.get_instance(&want.0) {
                            crate::tmux::queue_passive_resize(crate::tmux::PassiveResizeIntent {
                                session_id: want.0.clone(),
                                session_name: crate::tmux::Session::resolve_name_for_display(
                                    &want.0,
                                    &inst.title,
                                ),
                                cols: want.1,
                                rows: want.2,
                                // The user is viewing this session; its
                                // resize goes ahead of queued fleet work.
                                priority: true,
                            });
                            self.passive_pane_queued.insert(want.0, (want.1, want.2));
                        }
                    }
                }
            }
        }

        // The capture worker is the only capture source; with nothing new the cache keeps
        // its last-good content and the frame shows that or the empty state.
        self.apply_worker_capture(width, height, |s| &mut s.preview_cache);
    }

    /// Refresh terminal preview cache if needed (for host terminals)
    pub(super) fn refresh_terminal_preview_cache_if_needed(&mut self, width: u16, height: u16) {
        // Symmetric with `refresh_preview_cache_if_needed`: with live-send on the
        // host-terminal pane, keep it sized to the visible output area so a resize or
        // header toggle reflows the shell instead of waiting for a live re-enter.
        self.resize_live_pane_if_target(live_send::LiveSendTarget::Terminal, width, height);
        // Worker-only: no synchronous fallback. A cold or unchanged worker
        // leaves the last-good cache content on screen.
        self.apply_worker_capture(width, height, |s| &mut s.terminal_preview_cache);
    }

    /// Refresh container terminal preview cache if needed
    fn refresh_container_terminal_preview_cache_if_needed(&mut self, width: u16, height: u16) {
        // Same as the host-terminal path, for the in-container shell.
        self.resize_live_pane_if_target(
            live_send::LiveSendTarget::ContainerTerminal,
            width,
            height,
        );
        self.apply_worker_capture(width, height, |s| &mut s.container_terminal_preview_cache);
    }

    pub(super) fn refresh_tool_preview_cache_if_needed(
        &mut self,
        width: u16,
        height: u16,
        tool_name: &str,
    ) {
        // Same as the terminal paths, for this tool pane (lazygit, yazi, etc.).
        self.resize_live_pane_if_target(
            live_send::LiveSendTarget::Tool(tool_name.to_string()),
            width,
            height,
        );
        self.apply_worker_capture(width, height, |s| &mut s.tool_preview_cache);
    }

    /// Record the output pane's text layout for the drag-select handlers. `total_lines`
    /// is the parsed scrollback length; `first_line` comes from the same `compute_scroll`
    /// the renderer feeds to `Paragraph::scroll`, so the snapshot agrees cell-for-cell
    /// with what was painted this frame.
    fn set_preview_text_view(&mut self, pane: Rect, total_lines: usize) {
        let first_line = preview::compute_scroll(
            total_lines,
            pane.height as usize,
            self.preview_scroll_offset,
        );
        self.preview_text_view = crate::tui::home::PreviewTextView {
            pane,
            first_line: first_line as usize,
            total_lines,
        };
    }

    /// The preview cache backing whatever the pane shows, resolving the sandbox
    /// container-vs-host split for Terminal view. Shared by the scroll clamp, the scroll
    /// indicator and the drag-select copy so they read what the renderer painted.
    pub(super) fn active_preview_cache(&self) -> &super::PreviewCache {
        match &self.view_mode {
            ViewMode::Structured => &self.preview_cache,
            ViewMode::Tool(_) => &self.tool_preview_cache,
            ViewMode::Terminal => {
                let mode = self
                    .selected_session
                    .as_ref()
                    .and_then(|id| self.get_instance(id).map(|inst| (id, inst)))
                    .map(|(id, inst)| {
                        if inst.is_sandboxed() {
                            self.get_terminal_mode(id)
                        } else {
                            TerminalMode::Host
                        }
                    })
                    .unwrap_or(TerminalMode::Host);
                match mode {
                    TerminalMode::Container => &self.container_terminal_preview_cache,
                    TerminalMode::Host => &self.terminal_preview_cache,
                }
            }
        }
    }

    pub(super) fn active_preview_cursor(&self) -> Option<crate::tmux::PaneCursor> {
        let cache = self.active_preview_cache();
        let target = cache.capture_target.as_deref()?;
        if self.preview_capture_target.as_deref() != Some(target) {
            return None;
        }
        let worker = self.preview_capture_worker.as_ref()?;
        worker
            .capture_identity_is_current(target, cache.capture_generation)
            .then_some(cache.cursor)
            .flatten()
    }
    fn active_captured_lines(&self) -> usize {
        self.active_preview_cache().captured_lines
    }

    /// Paint the preview and refresh geometry used by selection and live-send.
    fn render_preview(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.structured_transcript_painted = false;
        if self.system_health_open {
            self.preview_outer_area = area;
            self.preview_area = area;
            self.preview_pane_area = area;
            self.preview_visible_rows = area.height as usize;
            self.sync_preview_capture_worker(None);
            crate::tui::components::diagnostics::render_system_health(
                frame,
                area,
                theme,
                &self.metrics,
                self.system_health_scroll,
            );
            return;
        }
        if self.render_suggestions_pane(frame, area, theme) {
            return;
        }
        let compact = responsive::is_narrow(area.width, self.narrow_breakpoint);
        let (border_color, title_color) = match self.view_mode {
            ViewMode::Structured => (theme.border, theme.title),
            ViewMode::Terminal | ViewMode::Tool(_) => {
                (theme.terminal_border, theme.terminal_border)
            }
        };
        // Live-send swaps the preview border and title to `accent` so the pane matches
        // the compose modal: otherwise the only tell that keystrokes go to the agent is
        // the status banner, which scrolls off in compact layouts. The title is
        // overridden too, so entering live mode from Terminal/Tool views (where
        // `title_color` is `terminal_border`) stays consistent.
        let (border_color, title_color) = if self.live_send.is_some() {
            (theme.accent, theme.accent)
        } else {
            (border_color, title_color)
        };

        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .padding(Padding::horizontal(1));

        let window = frame.area();
        let split = (window.width >= self.split_terminal_min_width
            && window.height >= self.split_terminal_min_height
            && self.split_terminal_applies())
        .then(|| split_preview_rects(block.inner(area), self.split_terminal_height_percent))
        .flatten();
        // Split mode hands the whole single-preview path the focused half, so geometry,
        // scroll, selection and mouse hits all describe it; the other half is paint-only.
        let inner = match (&split, &self.view_mode) {
            (Some(s), ViewMode::Terminal) => s.terminal,
            (Some(s), _) => s.agent,
            (None, _) => block.inner(area),
        };
        // Info headers are off while split: two headers would leave a worktree agent a
        // couple of output rows, and the passive fleet would size every pane to match.
        let show_info = self.show_preview_info && split.is_none();

        // The title names the selected session with its status icon, plus the view when it
        // isn't the agent's; with no session selected, just the view.
        let view_label = match &self.view_mode {
            ViewMode::Structured => None,
            ViewMode::Terminal => Some("terminal".to_owned()),
            ViewMode::Tool(name) => Some(name.clone()),
        };
        let session_title: Option<Line> = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .map(|inst| {
                let idle_age = inst.idle_age();
                let is_fresh_idle = matches!(idle_age, Some(age) if age < self.idle_decay_window);
                // An archived/trashed row is parked and its body renders the
                // placeholder, so force the title icon to the stopped glyph:
                // a stale pre-poll status could otherwise show a live spinner.
                // Error/Deleting are live delete-op states and keep their icon.
                let (icon, icon_color) = if (inst.is_archived() || inst.is_trashed())
                    && !matches!(inst.status, Status::Error | Status::Deleting)
                {
                    (ICON_STOPPED, theme.dimmed)
                } else if inst.is_shown_dormant() {
                    // Dormant (idle-reaped, resumable) structured worker;
                    // distinct glyph + dim amber. See #2250.
                    (ICON_DORMANT, theme.dormant())
                } else {
                    match inst.status {
                        Status::Running => (spinner_running(&inst.created_at), theme.running),
                        Status::Waiting => (spinner_waiting(&inst.created_at), theme.waiting),
                        Status::Idle if is_fresh_idle => (
                            spinner_idle_fresh(&inst.created_at, inst.idle_entered_at),
                            theme.idle_color_at_age(idle_age, self.idle_decay_window),
                        ),
                        Status::Idle => (
                            ICON_IDLE,
                            theme.idle_color_at_age(idle_age, self.idle_decay_window),
                        ),
                        Status::Unknown => (ICON_UNKNOWN, theme.waiting),
                        Status::Stopped => (ICON_STOPPED, theme.dimmed),
                        Status::Error => (ICON_ERROR, theme.error),
                        Status::Starting => (spinner_starting(&inst.created_at), theme.dimmed),
                        Status::Deleting => (ICON_DELETING, theme.waiting),
                        Status::Creating => (spinner_starting(&inst.created_at), theme.accent),
                    }
                };
                let mut spans = vec![
                    Span::raw(" "),
                    Span::styled(icon, Style::default().fg(icon_color)),
                    Span::raw(" "),
                    Span::styled(inst.title.clone(), Style::default().fg(title_color).bold()),
                ];
                if let Some(view) = &view_label {
                    spans.push(Span::styled(
                        format!(" \u{00b7} {view}"),
                        Style::default().fg(title_color),
                    ));
                }
                spans.push(Span::raw(" "));
                Line::from(spans)
            })
            .or_else(|| {
                view_label
                    .map(|view| Line::styled(format!(" {view} "), Style::default().fg(title_color)))
            });
        let title_width = session_title.as_ref().map_or(0, Line::width);
        if let Some(line) = session_title {
            block = block.title(line);
        }

        if !compact {
            // Advertise the info-header toggle, which applies in every view mode. A compact
            // layout has no room beside the session title.
            let key = self.key_label(ActionId::TogglePreviewInfo);
            let hint_text = if split.is_some() || key.is_empty() {
                String::new()
            } else if show_info {
                format!(" hide info with {key} ")
            } else {
                format!(" show info with {key} ")
            };
            let hint_style = Style::default().fg(theme.dimmed).italic();

            // With the info section hidden the inner ` Output ` banner that usually
            // carries the scroll indicator is gone, so surface the indicator here. The
            // output paragraph then claims the full inner, so the visible height is
            // `inner_height`, matching `PreviewLayout::compute(..).output.height`. A
            // mounted structured preview owns its own scroll state, and the generic
            // indicator reads the tmux cache, which is stale or empty for it.
            let structured_mounted = self.structured_preview.is_some();
            let scroll_indicator = if !show_info && !structured_mounted {
                let visible_height = inner.height as usize;
                let captured_lines = self.active_captured_lines();
                format_scroll_indicator(captured_lines, visible_height, self.preview_scroll_offset)
            } else {
                None
            };

            // The session title comes first: the hint drops before it would draw over it,
            // then the indicator. Two corners and a one-column gap stay clear.
            let room = (area.width as usize).saturating_sub(title_width + 3);
            let mut hint_spans = vec![Span::styled(hint_text, hint_style)];
            if let Some(ind) = scroll_indicator {
                hint_spans.push(Span::styled(ind, hint_style));
            }
            while hint_spans.iter().map(Span::width).sum::<usize>() > room {
                hint_spans.remove(0);
            }
            block = block.title_top(Line::from(hint_spans).right_aligned());
        }

        self.preview_area = inner;
        // Keep the outer rect for partial redraws; using `inner` would nest the block.

        self.preview_outer_area = area;
        self.diff_area = Rect::default();
        // The agent-pane sub-rect of `inner`: the full inner when the info header is
        // hidden or the layout is compact, otherwise inner shifted past the info section,
        // the same split `Preview::render_with_cache` makes and what live mode sizes the
        // tmux pane to. The Agent branch refines this once it resolves the instance.
        self.preview_pane_area = inner;
        // Track the rows the output body paints into, shared with the scroll clamp and
        // the live banner so their math matches the renderer. Each view branch refines it
        // to its real `pane_area.height`; this seed serves the no-output paths.
        self.preview_visible_rows = inner.height as usize;
        // Seed the text-view snapshot inert: the output branches refine it once they know
        // their pane rect and line count, and the no-scrollback paths leave it here so a
        // drag-select over them does nothing.
        let previous_text_area = self.preview_text_view.pane;
        self.preview_text_view = crate::tui::home::PreviewTextView::default();
        frame.render_widget(block, area);

        // An archived session's pane was killed, so short-circuit every view mode to the
        // calm placeholder instead of forking captures that come back empty and surface
        // as "No output available".
        let live_send_active = self.live_send.is_some();
        let selected_archived = !live_send_active
            && self
                .selected_session
                .as_ref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|inst| inst.is_archived() && !inst.is_trashed());

        // A pane that is simply gone, with no diagnostic detail, carries the generic
        // gone-error; present it as a calm "Stopped" placeholder, while a real crash
        // keeps its specific red message. Covers a just-unarchived row.
        //
        // Structured view only: the gone-error is about the agent pane, and Tool /
        // Terminal views show independently live panes the placeholder must not hide.
        // Trash reads retained content instead of capturing a pane.
        let selected_trashed = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|inst| inst.is_trashed());

        let selected_stopped = !live_send_active
            && !selected_archived
            && !selected_trashed
            && matches!(self.view_mode, ViewMode::Structured)
            && self
                .selected_session
                .as_ref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|inst| {
                    inst.status == Status::Stopped
                        && inst.last_error.as_deref()
                            != Some(crate::session::TMUX_SERVER_UNREACHABLE_ERROR)
                });

        // A structured (ACP) session has no agent tmux pane; its transcript lives in the
        // `aoe serve` daemon, so capturing the generated pane name would show an empty
        // ` Output ` forever. Structured view only: Terminal and Tool show live panes.
        let selected_structured = !live_send_active
            && !selected_archived
            && !selected_trashed
            && matches!(self.view_mode, ViewMode::Structured)
            && self
                .selected_session
                .as_ref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|inst| inst.is_structured() && inst.status != Status::Creating);

        // Keep the capture worker pointed at whatever pane this view shows, and tuned to
        // the live-send cadence, before any refresh reads it. Done once here so the
        // creating / no-selection / archived / stopped paths also retarget or idle it.
        let desired =
            if selected_archived || selected_trashed || selected_stopped || selected_structured {
                None
            } else {
                self.displayed_pane_tmux_name()
            };
        self.sync_preview_capture_worker(desired);
        let passive = if selected_archived || selected_trashed || selected_stopped {
            None
        } else {
            split.as_ref().and_then(|_| self.split_passive_tmux_name())
        };
        self.sync_split_capture_worker(passive);

        // The selected agent is observed, not resized, when Terminal view is split.
        let selected_owns_sync = (matches!(self.view_mode, ViewMode::Structured)
            || (matches!(self.view_mode, ViewMode::Terminal) && split.is_some()))
            && !selected_archived
            && !selected_trashed
            && !selected_stopped
            && !selected_structured;
        let fleet_exclude = if selected_owns_sync {
            self.selected_session.clone()
        } else {
            None
        };
        let fleet_inner = split.as_ref().map_or(inner, |rects| rects.agent);
        self.reconcile_passive_fleet(fleet_inner, compact, show_info, fleet_exclude.as_deref());

        if selected_archived {
            self.render_archived_preview(frame, inner, theme);
            self.paint_preview_selection(frame, theme);
            return;
        }

        if selected_trashed {
            self.structured_transcript_painted = true;
            self.render_trashed_preview(frame, inner, theme, previous_text_area);
            self.paint_preview_selection(frame, theme);
            return;
        }

        if selected_stopped {
            self.render_stopped_preview(frame, inner, theme);
            self.paint_preview_selection(frame, theme);
            return;
        }

        if selected_structured {
            // A mounted structured preview is first-class preview content: info header
            // on top (same `i` toggle as the terminal previews), streaming transcript
            // below, drag-select pointed at the painted rows.
            let selected_id = self.selected_session.clone();
            let mounted_matches = self
                .structured_preview
                .as_ref()
                .zip(selected_id.as_deref())
                .is_some_and(|(v, id)| v.session_id() == id);
            if mounted_matches {
                // Take/put-back so the view's `&mut` render can't
                // fight the instance lookup's shared borrow of self.
                let mut view = self.structured_preview.take();
                let inst = selected_id.as_deref().and_then(|id| self.get_instance(id));
                let layout = preview::PreviewLayout::compute(
                    inner,
                    compact,
                    show_info,
                    inst.map(preview::agent_info_height).unwrap_or(0),
                );
                if let (Some(info_area), Some(inst)) = (layout.info, inst) {
                    preview::Preview::render_info(
                        frame,
                        info_area,
                        inst,
                        theme,
                        self.idle_decay_window,
                    );
                }
                // No ` Output ` banner row: the transcript block has its own titled
                // border, so the banner slot stays a blank separator.
                let geometry = view
                    .as_mut()
                    .and_then(|v| v.render(frame, layout.output, theme));
                self.structured_preview = view;
                // The preview now carries the mounted transcript, so the live
                // geometry no longer describes what is on screen: the link and
                // copy guards read this to refuse the stale mapping.
                self.structured_transcript_painted = true;
                self.preview_pane_area = layout.output;
                if let Some(g) = geometry {
                    self.preview_visible_rows = g.text_area.height as usize;
                    self.preview_text_view = crate::tui::home::PreviewTextView {
                        pane: g.text_area,
                        first_line: g.first_line,
                        total_lines: g.total_lines,
                    };
                }
                self.paint_preview_selection(frame, theme);
                return;
            }
            if self.structured_preview_pending {
                // A mount is underway: render a quiet beat instead of the wordy "press
                // Enter" page, which would flash on every selection.
                let para = Paragraph::new(Line::from(Span::styled(
                    "…",
                    Style::default().fg(theme.dimmed),
                )))
                .alignment(Alignment::Center);
                frame.render_widget(para, inner);
                return;
            }
            self.render_structured_preview(frame, inner, theme);
            self.paint_preview_selection(frame, theme);
            return;
        }

        if let Some(split) = &split {
            self.render_split_passive_half(frame, split, compact, theme);
        }

        match self.view_mode {
            ViewMode::Structured => {
                // Check if selected session is being created (show hook progress)
                let is_creating = !live_send_active
                    && self
                        .selected_session
                        .as_ref()
                        .and_then(|id| self.get_instance(id))
                        .is_some_and(|inst| inst.status == Status::Creating);

                if is_creating {
                    self.render_creating_preview(frame, inner, theme);
                } else {
                    // Size the tmux pane and cache to the same output rect the renderer
                    // paints into, through the one `PreviewLayout::compute` that
                    // `render_with_cache` uses: `layout.output` already accounts for the
                    // info header and banner row, so there is no second subtraction and
                    // no parallel split to drift.
                    let pane_area = self
                        .selected_session
                        .as_ref()
                        .and_then(|id| self.get_instance(id))
                        .map(|inst| {
                            preview::PreviewLayout::compute(
                                inner,
                                compact,
                                show_info,
                                preview::agent_info_height(inst),
                            )
                            .output
                        })
                        .unwrap_or(inner);
                    self.preview_pane_area = pane_area;
                    self.preview_visible_rows = pane_area.height as usize;
                    // Refresh the raw `content` cache and the parsed `Text<'static>`
                    // under `&mut self.preview_cache`, so the shared borrows of
                    // `parsed_text` and `get_instance` can coexist in the render call.
                    let cap_start = Instant::now();
                    self.refresh_preview_cache_if_needed(pane_area.width, pane_area.height);
                    self.preview_timings.apply = cap_start.elapsed();
                    let parse_start = Instant::now();
                    self.preview_cache.ensure_parsed();
                    self.preview_timings.parse = parse_start.elapsed();
                    let total_lines = self
                        .preview_cache
                        .parsed_text
                        .as_ref()
                        .map_or(0, |t| t.lines.len());
                    self.set_preview_text_view(pane_area, total_lines);

                    if let Some(id) = &self.selected_session {
                        if let Some(inst) = self.get_instance(id) {
                            Preview::render_with_cache(
                                frame,
                                inner,
                                inst,
                                CachedPreview::new(
                                    self.preview_cache.parsed_text.as_ref(),
                                    self.preview_cache.is_pending_for(id),
                                ),
                                self.preview_scroll_offset,
                                theme,
                                self.idle_decay_window,
                                compact,
                                show_info,
                            );
                        }
                    } else {
                        let hint = Paragraph::new("Select a session to preview")
                            .style(Style::default().fg(theme.dimmed))
                            .alignment(Alignment::Center);
                        frame.render_widget(hint, inner);
                    }
                }
            }
            ViewMode::Terminal => {
                // Clone id early to avoid borrow conflicts
                let selected_id = self.selected_session.clone();

                if let Some(id) = selected_id {
                    let terminal_mode = self.effective_terminal_mode(&id);

                    // Same single-source split as the Agent branch: the tmux pane is
                    // sized to `PreviewLayout::compute(..).output`, which
                    // `render_terminal_preview` paints into. Sizing to `inner.height`
                    // instead clipped the top of the shell on every frame whenever the
                    // info header was visible.
                    let pane_area = self
                        .get_instance(&id)
                        .map(|inst| {
                            preview::PreviewLayout::compute(
                                inner,
                                compact,
                                show_info,
                                preview::terminal_info_height(inst),
                            )
                            .output
                        })
                        .unwrap_or(inner);
                    self.preview_pane_area = pane_area;
                    self.preview_visible_rows = pane_area.height as usize;

                    // Refresh the matching cache and warm its `parsed_text`, so the
                    // render call can read it alongside `get_instance`.
                    match terminal_mode {
                        TerminalMode::Container => {
                            self.refresh_container_terminal_preview_cache_if_needed(
                                pane_area.width,
                                pane_area.height,
                            );
                            self.container_terminal_preview_cache.ensure_parsed();
                        }
                        TerminalMode::Host => {
                            self.refresh_terminal_preview_cache_if_needed(
                                pane_area.width,
                                pane_area.height,
                            );
                            self.terminal_preview_cache.ensure_parsed();
                        }
                    }
                    let cache = match terminal_mode {
                        TerminalMode::Container => &self.container_terminal_preview_cache,
                        TerminalMode::Host => &self.terminal_preview_cache,
                    };
                    let total_lines = cache.parsed_text.as_ref().map_or(0, |t| t.lines.len());
                    let scroll_offset = if self.preview_scroll_offset == 0
                        && !self.preview_explicit_tail
                        && self.preview_selection.is_none()
                        && self.live_send.is_none()
                    {
                        passive_capture_scroll_offset(
                            total_lines,
                            pane_area.height as usize,
                            cache.cursor,
                        )
                    } else {
                        self.preview_scroll_offset
                    };
                    self.preview_text_view = crate::tui::home::PreviewTextView {
                        pane: pane_area,
                        first_line: preview::compute_scroll(
                            total_lines,
                            pane_area.height as usize,
                            scroll_offset,
                        ) as usize,
                        total_lines,
                    };

                    // Now borrow instance for rendering
                    if let Some(inst) = self.get_instance(&id) {
                        let cache = match terminal_mode {
                            TerminalMode::Container => &self.container_terminal_preview_cache,
                            TerminalMode::Host => &self.terminal_preview_cache,
                        };

                        Preview::render_terminal_preview(
                            frame,
                            inner,
                            inst,
                            self.auxiliary_presence_for_view(inst),
                            CachedPreview::new(
                                cache.parsed_text.as_ref(),
                                cache.is_pending_for(&id),
                            ),
                            scroll_offset,
                            theme,
                            compact,
                            show_info,
                            &super::bindings::label(ActionId::Activate, self.strict_hotkeys),
                        );
                    }
                } else {
                    let hint = Paragraph::new("Select a session to preview terminal")
                        .style(Style::default().fg(theme.dimmed))
                        .alignment(Alignment::Center);
                    frame.render_widget(hint, inner);
                }
            }
            ViewMode::Tool(ref tool_name) => {
                let tool_name = tool_name.clone();
                let selected_id = self.selected_session.clone();

                if let Some(id) = selected_id {
                    // Same single-source split as the Agent branch: the pane is sized to
                    // `PreviewLayout::compute(..).output`, which the renderer paints into.
                    let pane_area = self
                        .get_instance(&id)
                        .map(|inst| {
                            preview::PreviewLayout::compute(
                                inner,
                                compact,
                                show_info,
                                preview::terminal_info_height(inst),
                            )
                            .output
                        })
                        .unwrap_or(inner);
                    self.preview_pane_area = pane_area;
                    self.preview_visible_rows = pane_area.height as usize;

                    self.refresh_tool_preview_cache_if_needed(
                        pane_area.width,
                        pane_area.height,
                        &tool_name,
                    );
                    self.tool_preview_cache.ensure_parsed();
                    let total_lines = self
                        .tool_preview_cache
                        .parsed_text
                        .as_ref()
                        .map_or(0, |t| t.lines.len());
                    self.set_preview_text_view(pane_area, total_lines);

                    if let Some(inst) = self.get_instance(&id) {
                        Preview::render_terminal_preview(
                            frame,
                            inner,
                            inst,
                            self.auxiliary_presence_for_view(inst),
                            CachedPreview::new(
                                self.tool_preview_cache.parsed_text.as_ref(),
                                self.tool_preview_cache.is_pending_for(&id),
                            ),
                            self.preview_scroll_offset,
                            theme,
                            compact,
                            show_info,
                            &super::bindings::label(ActionId::Activate, self.strict_hotkeys),
                        );
                    }
                } else {
                    let hint = Paragraph::new("Select a session to preview tool")
                        .style(Style::default().fg(theme.dimmed))
                        .alignment(Alignment::Center);
                    frame.render_widget(hint, inner);
                }
            }
        }

        // In live-send, place a real terminal cursor at the target pane's cursor cell:
        // `capture-pane` carries cell text and SGR color but no cursor, so without this
        // the preview shows none for programs that rely on the hardware cursor. Programs
        // that paint their own caret clear `cursor_flag`, so nothing is painted over them
        // and there is no double cursor.
        if let Some(pos) = self.live_preview_cursor_pos() {
            frame.set_cursor_position(pos);
        }

        // Hyperlink underlines go under the selection highlight: a link inside
        // a drag should still read as selected.
        self.paint_preview_links(frame.buffer_mut());

        // Selection highlight goes last so it sits on top of whatever the view mode
        // painted. `preview_selection` is populated only during a live drag or a
        // finalized highlight, so this is otherwise a no-op.
        self.paint_preview_selection(frame, theme);
    }

    /// Underline the hyperlink spans on the visible preview rows: the host terminal
    /// never sees the OSC 8 (the grid drops it) and has no URL to match, so without the
    /// underline a link whose text is not itself a URL is indistinguishable from the
    /// output around it. It is the affordance for `preview_link_at`.
    pub(super) fn paint_preview_links(&self, buf: &mut Buffer) {
        // Same guards as `preview_link_at`, so an underline always marks a clickable
        // link: an overlay swallows the click (and paints over these cells, leaving the
        // backend to wrap its own text in OSC 8), and transcript rows are not the
        // capture's links.
        if self.has_non_live_send_overlay() {
            return;
        }
        let view = self.preview_text_view;
        let pane = view.pane;
        if pane.width == 0 || pane.height == 0 {
            return;
        }
        let cache = self.active_preview_cache();
        let Some(text) = cache.parsed_text.as_ref() else {
            return;
        };
        let buf_area = buf.area;
        let mut cells = Some(
            self.hyperlink_cells
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for row_offset in 0..pane.height {
            let index = view.first_line + row_offset as usize;
            let Some(line) = text.lines.get(index) else {
                break;
            };
            for span in crate::tui::links::link_spans_for_line(
                line,
                pane.width,
                cache.links_on(index),
                &self.preview_link_prefixes,
            ) {
                for col in span.start..span.end {
                    let pos = (pane.x + col, pane.y + row_offset);
                    if !buf_area.contains(Position::from(pos)) {
                        continue;
                    }
                    buf[pos].modifier |= Modifier::UNDERLINED;
                    // The URI lives outside the `Buffer`, so ratatui's diff cannot see a
                    // target change on otherwise identical cells: the same label repointed
                    // would leave the terminal holding the old target. Hand linked cells
                    // to the backend every frame instead.
                    buf[pos].set_diff_option(ratatui::buffer::CellDiffOption::AlwaysUpdate);
                    // Hand the target to the backend too, so the host terminal gets a
                    // real hyperlink rather than an underline it cannot act on.
                    if let Some(cells) = cells.as_mut() {
                        cells.insert(pos.0, pos.1, &span.uri);
                    }
                }
            }
        }
    }

    /// Where to paint the live-send cursor this frame, mapping the agent pane's
    /// `(cursor_x, cursor_y)` onto the preview's output rect, or `None` for no cursor.
    ///
    /// Only while live-send is active and the preview sits at the live tail
    /// (`preview_scroll_offset == 0`), since over scrolled-back history the cursor would
    /// land on the wrong row. The worker publishes a cursor for every previewed pane, so
    /// this also gates on `position_reliable`, false while the pane scrolled mid-capture.
    fn live_preview_cursor_pos(&self) -> Option<Position> {
        if self.live_send.is_none() || self.preview_scroll_offset != 0 {
            return None;
        }
        let cursor = self.active_preview_cursor()?;
        if !cursor.position_reliable {
            return None;
        }
        map_live_preview_cursor(
            self.preview_pane_area,
            self.preview_visible_rows,
            self.preview_text_view.total_lines,
            cursor,
        )
    }

    /// Apply the drag-select highlight to cells inside the preview pane, reversing
    /// bg/fg for contrast against arbitrary agent output like a terminal's own selection.
    /// Walks the frame buffer rather than re-rendering, so the preview keeps its existing
    /// styles. Cells outside the buffer are skipped: a resize mid-drag can leave a stale
    /// extent off-screen for a frame.
    fn paint_preview_selection(&mut self, frame: &mut Frame, theme: &Theme) {
        let Some(sel) = self.preview_selection else {
            return;
        };
        let view = self.preview_text_view;
        let pane = view.pane;
        // Screen rects for the visible slice: a selection scrolled partly off screen
        // paints only the rows still in view, while the copy spans the full range.
        let segments = sel.screen_flow_rects(view);
        // Capture the selected text only on the first render after a finalized drag;
        // later renders just keep painting. The copy comes from the parsed scrollback
        // cache, so it includes lines that scrolled out of view.
        let capture = self.preview_copy_pending;
        if capture {
            self.preview_copy_pending = false;
            if !self.request_retained_selection_copy() {
                self.preview_copy_text = self.extract_preview_selection_text();
            }
        }
        if segments.is_empty() {
            return;
        }
        let buf = frame.buffer_mut();
        let buf_area = buf.area;
        // After release the highlight darkens slightly so "finalized + copied" reads
        // differently from an in-progress drag.
        let bg = if sel.finalized {
            theme.selection
        } else {
            theme.session_selection
        };
        for segment in segments {
            let clipped = segment.intersection(pane);
            if clipped.width == 0 || clipped.height == 0 {
                continue;
            }
            for row in clipped.y..clipped.bottom() {
                for col in clipped.x..clipped.right() {
                    if !buf_area.contains(Position::from((col, row))) {
                        continue;
                    }
                    let cell = &mut buf[(col, row)];
                    cell.set_bg(bg);
                    // Force a high-contrast foreground so ANSI-painted bright/dim agent
                    // output stays readable on the new background.
                    cell.set_fg(theme.text);
                }
            }
        }
    }

    fn render_creating_preview(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let selected_id = match &self.selected_session {
            Some(id) => id.clone(),
            None => return,
        };

        let inst = match self.get_instance(&selected_id) {
            Some(inst) => inst,
            None => return,
        };

        let spinner = spinners::orbit()
            .set_interval(Duration::from_millis(400))
            .current_frame();

        // Info section (3 lines) + separator + hook output
        let info_height: u16 = 4;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(info_height), Constraint::Min(1)])
            .split(area);

        // Info lines
        let info_lines = vec![
            Line::from(vec![
                Span::styled("Title:   ", Style::default().fg(theme.dimmed)),
                Span::styled(&inst.title, Style::default().fg(theme.text).bold()),
            ]),
            Line::from(vec![
                Span::styled("Path:    ", Style::default().fg(theme.dimmed)),
                Span::styled(&inst.project_path, Style::default().fg(theme.text)),
            ]),
            Line::from(vec![
                Span::styled("Status:  ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    format!("{} Creating...", spinner),
                    Style::default().fg(theme.accent),
                ),
            ]),
            Line::from(""),
        ];
        frame.render_widget(Paragraph::new(info_lines), chunks[0]);

        // Hook output section
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(theme.border))
            .title(" Hook Output ")
            .title_style(Style::default().fg(theme.dimmed));

        let inner = block.inner(chunks[1]);
        frame.render_widget(block, chunks[1]);

        let progress = self.creating_hook_progress.get(&selected_id);
        let inner_height = inner.height as usize;

        if let Some(progress) = progress {
            let mut lines: Vec<Line> = Vec::new();

            // Current hook command
            if let Some(ref cmd) = progress.current_hook {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {} ", spinner),
                        Style::default().fg(theme.accent).bold(),
                    ),
                    Span::styled(cmd.as_str(), Style::default().fg(theme.text)),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!(" {} Preparing...", spinner),
                    Style::default().fg(theme.dimmed),
                )));
            }

            // Show the last N lines of output that fit
            let max_output = inner_height.saturating_sub(3);
            let start = progress.hook_output.len().saturating_sub(max_output);
            for line in &progress.hook_output[start..] {
                lines.push(Line::from(Span::styled(
                    format!("  {}", line),
                    Style::default().fg(theme.dimmed),
                )));
            }

            // Pad and add cancel hint
            let used = lines.len();
            let available = inner_height.saturating_sub(1);
            for _ in used..available {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(vec![
                Span::styled(" Press ", Style::default().fg(theme.dimmed)),
                Span::styled("Ctrl+C", Style::default().fg(theme.hint)),
                Span::styled(" to cancel", Style::default().fg(theme.dimmed)),
            ]));

            frame.render_widget(Paragraph::new(lines), inner);
        } else {
            let hint = Paragraph::new(format!(" {} Setting up session...", spinner))
                .style(Style::default().fg(theme.dimmed));
            frame.render_widget(hint, inner);
        }
    }

    /// Calm placeholder for an archived session: archiving kills the pane, so the
    /// capture path would render "No output available". Points at `z` to bring the row
    /// back.
    fn render_archived_preview(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let inst = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id));
        let title = inst.map(|i| i.title.clone()).unwrap_or_default();

        // A permanent delete in flight is a live operation on this row, so say so; the
        // parked placeholder's unarchive hint would race the purge.
        if inst.is_some_and(|i| i.status == Status::Deleting) {
            self.render_shelf_deleting_preview(frame, area, theme, &title);
            return;
        }

        let key = self.key_label(ActionId::ToggleArchive);
        let parked = if title.is_empty() {
            "This session is parked. Its agent was stopped.".to_string()
        } else {
            format!("\"{}\" is parked. Its agent was stopped.", title)
        };
        render_placeholder(
            frame,
            area,
            theme,
            Placeholder {
                heading: "Archived",
                body: parked.into(),
                inst,
                hint: (!key.is_empty()).then(|| press_hint(theme, key, " to unarchive it.")),
                wrap: true,
            },
        );
    }

    /// Shared "Deleting" takeover for the archived/trashed placeholders while a
    /// permanent delete runs. No hints: acting on the row would race the purge.
    fn render_shelf_deleting_preview(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        title: &str,
    ) {
        let body = if title.is_empty() {
            "This session is being permanently deleted.".to_string()
        } else {
            format!("\"{}\" is being permanently deleted.", title)
        };
        render_placeholder(
            frame,
            area,
            theme,
            Placeholder {
                heading: "Deleting",
                body: body.into(),
                inst: None,
                hint: None,
                wrap: true,
            },
        );
    }

    fn render_trashed_preview(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        previous_text_area: Rect,
    ) {
        let inst = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id));
        if inst.is_some_and(|i| i.status == Status::Deleting) {
            let title = inst.map(|i| i.title.clone()).unwrap_or_default();
            self.render_shelf_deleting_preview(frame, area, theme, &title);
            return;
        }
        let mut errors = Vec::new();
        push_shelf_error_lines(&mut errors, inst, theme);
        let height = errors
            .iter()
            .map(|line| line.width().div_ceil(usize::from(area.width.max(1))).max(1))
            .sum::<usize>()
            .min(usize::from(area.height / 3)) as u16;
        let areas = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).split(area);
        frame.render_widget(Paragraph::new(errors).wrap(Wrap { trim: false }), areas[0]);
        let area = areas[1];
        let matching = self
            .retained_preview
            .as_ref()
            .is_some_and(|view| inst.is_some_and(|inst| view.matches(inst)));
        let focused = self.retained_reader_focused();
        if matching {
            let (geometry, changed) = self.retained_preview.as_mut().unwrap().render(
                frame,
                area,
                theme,
                self.retained_scroll_offset,
                focused,
            );
            if changed || previous_text_area != geometry.text_area {
                self.clear_preview_selection();
            }
            if let Some(offset) = self
                .retained_preview
                .as_ref()
                .and_then(|view| view.effective_offset())
            {
                self.retained_scroll_offset = offset;
            }
            self.preview_pane_area = geometry.text_area;
            self.preview_visible_rows = geometry.text_area.height as usize;
            self.preview_text_view = crate::tui::home::PreviewTextView {
                pane: geometry.text_area,
                first_line: geometry.first_line,
                total_lines: geometry.total_lines,
            };
        } else {
            frame.render_widget(
                Paragraph::new("Trash · read-only\nLoading retained transcript…")
                    .style(Style::default().fg(theme.hint)),
                area,
            );
        }
    }

    /// The action's primary key in the active hotkey mode, or "" when it is unbound.
    pub(super) fn key_label(&self, id: ActionId) -> String {
        super::bindings::label(id, self.strict_hotkeys)
    }

    /// "Press <activate key> {tail}", or nothing when activation is unbound.
    fn activate_hint(&self, theme: &Theme, tail: &'static str) -> Option<Line<'static>> {
        let key = self.key_label(ActionId::Activate);
        (!key.is_empty()).then(|| press_hint(theme, key, tail))
    }

    /// Calm placeholder for a pane that is simply gone (the generic gone-error), in
    /// place of the red crash error; the row's status icon still signals the state.
    fn render_stopped_preview(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        render_placeholder(
            frame,
            area,
            theme,
            Placeholder {
                heading: "Stopped",
                body: "This session isn't running.".into(),
                inst: None,
                hint: self.activate_hint(theme, " to start it."),
                wrap: false,
            },
        );
    }

    /// Placeholder for a structured-view session: it has no agent tmux pane to capture
    /// (the transcript lives in the `aoe serve` daemon), so explain how to open the real
    /// view instead of leaving ` Output ` blank.
    fn render_structured_preview(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let inst = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id));
        let title = inst.map(|i| i.title.clone()).unwrap_or_default();
        let agent = inst.and_then(|i| i.agent_name.clone());
        let body = {
            let name = if title.is_empty() {
                "This session".to_string()
            } else {
                format!("\"{title}\"")
            };
            match agent {
                Some(agent) => {
                    format!("{name} runs {agent} as a structured transcript, not a terminal pane.")
                }
                None => format!("{name} renders as a structured transcript, not a terminal pane."),
            }
        };
        render_placeholder(
            frame,
            area,
            theme,
            Placeholder {
                heading: "Structured view",
                body: body.into(),
                inst: None,
                hint: self.activate_hint(theme, " to open the transcript."),
                wrap: false,
            },
        );
    }

    /// Show the first line of the last submitted prompt as a clipped footer.
    fn render_last_prompt_footer(&self, frame: &mut Frame, area: Rect, theme: &Theme, text: &str) {
        // `text` is the scrape's first prompt line, already whitespace-collapsed
        // and length-capped; the paragraph clips whatever still overruns the row.
        let spans = vec![
            Span::styled(
                " ↑ last prompt: ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(text.to_string(), Style::default().fg(theme.dimmed)),
        ];
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// A hidden running pull's progress, for the end of the key line.
    fn hidden_pull_badge(&self, theme: &Theme) -> Option<Span<'static>> {
        let snapshot = self.hidden_pull.as_ref()?;
        let spinner = spinners::dots()
            .set_interval(Duration::from_millis(220))
            .current_frame();
        Some(Span::styled(
            super::update_bar::hidden_pull_badge(snapshot, spinner),
            Style::default().fg(theme.accent).bold(),
        ))
    }

    fn render_status_bar(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // The bar is on screen from here, so a queued flash can start counting.
        self.arm_status_flash();
        // Action feedback takes precedence over a hovered link target.
        let hovered = (!self.live_send_pending_leader)
            .then(|| self.hovered_link())
            .flatten()
            .map(|uri| format!("\u{1f517} {uri}"));
        let transient = self.status_flash_text().map(str::to_string).or(hovered);
        if let Some(text) = transient {
            let mut spans = Vec::new();
            let mut budget = area.width as usize;
            let visible_live = self.live_send.as_ref().filter(|_| self.show_shortcut_bar);
            let exit = visible_live.map(|state| {
                let chord = if state.exit_chords.is_empty() {
                    "?".to_string()
                } else {
                    live_send::display_chord_list(&state.exit_chords)
                };
                format!(" {chord} to exit ")
            });
            if visible_live.is_some() {
                let chip = " \u{25CF} LIVE ";
                budget = budget.saturating_sub(unicode_width::UnicodeWidthStr::width(chip));
                spans.push(Span::styled(
                    chip,
                    Style::default()
                        .fg(theme.background)
                        .bg(theme.running)
                        .bold(),
                ));
            }
            if let Some(exit) = exit.as_deref() {
                budget = budget.saturating_sub(unicode_width::UnicodeWidthStr::width(exit));
            }
            let text = truncate_to_width(&format!(" {text} "), budget);
            spans.push(Span::styled(text, Style::default().fg(theme.accent).bold()));
            if let Some(exit) = exit {
                spans.push(Span::styled(exit, Style::default().fg(theme.dimmed)));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)), area);
            return;
        }
        if !self.show_shortcut_bar && !(self.live_send.is_some() && self.live_send_pending_leader) {
            // With the bar hidden, the row is kept only for a hidden pull's progress.
            if let Some(badge) = self.hidden_pull_badge(theme) {
                frame.render_widget(
                    Paragraph::new(Line::from(vec![Span::raw(" "), badge])),
                    area,
                );
            }
            return;
        }
        // The leader menu can temporarily restore the hidden shortcut row.
        if let Some(state) = &self.live_send {
            let base_title = if state.title.is_empty() {
                "session"
            } else {
                state.title.as_str()
            };
            // Surface which pane keystrokes land on; the shared formatter keeps this in
            // lockstep with the compose dialog's title.
            let raw_title = live_send::format_target_label(base_title, &state.target);
            let chip = " \u{25CF} LIVE \u{2192} ";
            let chip_style = Style::default()
                .fg(theme.background)
                .bg(theme.running)
                .bold();

            // Ctrl+C in live mode is forwarded to the agent, so the footer flashes a
            // reminder for a few seconds that the keystroke landed there (#2894). The
            // scroll indicator and leader hint step aside so the row can't overflow.
            let flash_ctrl_c = self.live_send_ctrl_c_flash_active();

            // The leader is armed, so surface the live-send commands the next key can
            // pick instead of the exit hint.
            if self.live_send_pending_leader {
                if let Some(leader) = state.leader {
                    let lead = live_send::display_chord(leader);
                    let sidebar_cmd = if self.sidebar_collapsed {
                        "b show sidebar"
                    } else {
                        "b hide sidebar"
                    };
                    let swap_cmd = match state.target {
                        live_send::LiveSendTarget::Terminal
                        | live_send::LiveSendTarget::ContainerTerminal => "t agent",
                        _ => "t terminal",
                    };
                    let menu = format!(
                        "  {lead}:  k palette \u{00b7} {sidebar_cmd} \u{00b7} {swap_cmd} \u{00b7} | split \u{00b7} q exit "
                    );
                    let menu_budget = (area.width as usize)
                        .saturating_sub(unicode_width::UnicodeWidthStr::width(chip));
                    let menu = truncate_to_width(&menu, menu_budget);
                    let spans = vec![
                        Span::styled(chip, chip_style),
                        Span::styled(menu, Style::default().fg(theme.accent).bold()),
                    ];
                    frame.render_widget(Paragraph::new(Line::from(spans)), area);
                    return;
                }
            }

            // Built from the user's configured exit-chord list so the hint always shows
            // what exits live mode for them. An empty list (parse_chord_list falls back
            // to the defaults) renders "?" so the mode never looks inescapable.
            let chord = if state.exit_chords.is_empty() {
                "?".to_string()
            } else {
                live_send::display_chord_list(&state.exit_chords)
            };
            let suffix = " to exit ";
            // Compact reminder that the leader opens the command menu, so the palette
            // and sidebar toggle are discoverable. Empty when the leader is disabled.
            let mut leader_hint = if flash_ctrl_c {
                String::new()
            } else {
                state
                    .leader
                    .map(|l| format!(" \u{00b7} {} menu", live_send::display_chord(l)))
                    .unwrap_or_default()
            };
            // `preview_visible_rows` is the output-body height the renderer last painted
            // into, so the `[offset/max]` indicator agrees with the scroll math; deriving
            // it from `dimensions` with a fixed `- 1` over-counts whenever the info
            // header is hidden.
            let visible_height = self.preview_visible_rows;
            // Pull `captured_lines` from whichever cache is on screen: the Agent cache
            // would show a stale `[offset/max]` in Terminal/Tool live mode. Hidden while
            // the Ctrl+C flash needs the room.
            let mut scroll = if flash_ctrl_c {
                String::new()
            } else {
                format_scroll_indicator(
                    self.active_captured_lines(),
                    visible_height,
                    self.preview_scroll_offset,
                )
                .unwrap_or_default()
            };
            // The Ctrl+C reminder sits just before the exit chord so it reads as
            // "Ctrl+C sent to agent · <chord> to exit". Empty outside the flash window.
            let flash = if flash_ctrl_c {
                "Ctrl+C sent to agent \u{00b7} "
            } else {
                ""
            };
            let badge = self.hidden_pull_badge(theme);
            let kept_width = badge.as_ref().map_or(0, |badge| 2 + badge.width())
                + unicode_width::UnicodeWidthStr::width(chip)
                + 1 // single space after the chip
                + 2 // double space before the chord
                + unicode_width::UnicodeWidthStr::width(flash)
                + unicode_width::UnicodeWidthStr::width(chord.as_str())
                + unicode_width::UnicodeWidthStr::width(suffix);
            let (keep_scroll, keep_leader) = live_hints_fit(
                area.width as usize,
                kept_width,
                unicode_width::UnicodeWidthStr::width(scroll.as_str()),
                unicode_width::UnicodeWidthStr::width(leader_hint.as_str()),
            );
            if !keep_leader {
                leader_hint.clear();
            }
            if !keep_scroll {
                scroll.clear();
            }
            let fixed_width = kept_width
                + unicode_width::UnicodeWidthStr::width(leader_hint.as_str())
                + unicode_width::UnicodeWidthStr::width(scroll.as_str());
            let title_budget = (area.width as usize).saturating_sub(fixed_width);
            let title = truncate_to_width(&raw_title, title_budget);
            let mut spans: Vec<Span<'static>> = vec![
                Span::styled(chip, chip_style),
                Span::raw(" "),
                Span::styled(title, Style::default().fg(theme.text).bold()),
            ];
            if !scroll.is_empty() {
                spans.push(Span::styled(
                    scroll,
                    Style::default().fg(theme.dimmed).italic(),
                ));
            }
            spans.push(Span::raw("  "));
            if !flash.is_empty() {
                spans.push(Span::styled(
                    flash,
                    Style::default().fg(theme.running).bold(),
                ));
            }
            spans.push(Span::styled(
                chord,
                Style::default().fg(theme.accent).bold(),
            ));
            spans.push(Span::styled(suffix, Style::default().fg(theme.dimmed)));
            if !leader_hint.is_empty() {
                spans.push(Span::styled(
                    leader_hint,
                    Style::default().fg(theme.dimmed).italic(),
                ));
            }
            if let Some(badge) = badge {
                spans.push(Span::raw("  "));
                spans.push(badge);
            }
            frame.render_widget(Paragraph::new(Line::from(spans)), area);
            return;
        }

        let key_style = Style::default().fg(theme.accent).bold();
        let desc_style = Style::default().fg(theme.dimmed);
        let sep_style = Style::default().fg(theme.border);
        let strict = self.strict_hotkeys;

        // A committed search borrows bare `n` for match cycling while its bar and
        // `[i/N]` counter are gone, so the mode is otherwise invisible (#3038). Say so.
        let committed_search = !self.search_active && !self.search_matches.is_empty();

        // Priority-tagged shortcut groups: lower priority survives longer when the footer
        // can't fit everything (iPhone Mosh landscape is ~80 cols). Essentials (Enter / Help
        // / the running web dashboard) survive first; Diff / Search / Mode / Group drop
        // first. Groups render in declaration order, joined with · at render time.
        let mk = |key: &str, desc: &str| -> Vec<Span<'static>> {
            vec![
                Span::styled(format!("{} ", key), key_style),
                Span::styled(desc.to_string(), desc_style),
            ]
        };
        // Key-only entry for keys universal enough that a description is noise (? and /),
        // saving footer width at iPhone-Mosh sizes.
        let mk_key =
            |key: &str| -> Vec<Span<'static>> { vec![Span::styled(key.to_string(), key_style)] };

        // The activation keys, shown as one-cell glyphs while on their defaults.
        let activation = |id: ActionId, default: &str, glyph: &str| {
            let label = super::bindings::label(id, strict);
            let label = if label == default {
                glyph.to_string()
            } else {
                label.replace("Ctrl+", "^")
            };
            (super::bindings::key_event(id, strict), label)
        };
        let (kenter, enter_label) = activation(ActionId::Activate, "Enter", "↵");
        let (ktab, tab_label) = activation(ActionId::ActivateAlt, "Tab", "⇥ ");
        // Click key and compact label (`^G`) for an action's chord in the active mode.
        let bound = |id: ActionId| {
            (
                super::bindings::key_event(id, strict),
                super::bindings::label(id, strict).replace("Ctrl+", "^"),
            )
        };

        // Shortcut groups carry a priority, optional key action, and display spans.
        let mut groups: Vec<(u8, Option<KeyEvent>, Vec<Span<'static>>)> = Vec::new();
        let mut serving_status = None;
        // The focused suggestions pane lists its own keys.
        if self.suggestions_focused {
            groups.push((
                0,
                Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                mk("Esc", "Sessions"),
            ));
        } else if !self.selected_is_trashed() {
            // Other-TUI indicator, shown when more than one `aoe` TUI is alive: two TUIs
            // watching the same sessions clash over pane sizes (tmux reflows to the smallest
            // client). Recomputed on a throttle in the app loop, not per frame.
            if self.active_tui_count > 1 {
                groups.push((
                    0,
                    None,
                    vec![Span::styled(
                        format!(" \u{25C9} {} watching ", self.active_tui_count),
                        Style::default().fg(theme.accent).bold(),
                    )],
                ));
            }

            // Pending-paste indicator: text captured at the home view that couldn't be routed
            // yet (no runnable session selected). The hint says the paste didn't vanish;
            // `m` after selecting a runnable session drains it into the compose dialog.
            if let Some(buf) = &self.pending_paste {
                if !buf.is_empty() {
                    let (click, key) = bound(ActionId::SendMessage);
                    let desc = format!("send {} buffered", buf.chars().count());
                    let mut spans = mk(&key, &desc);
                    spans[1] = Span::styled(desc, Style::default().fg(theme.running).bold());
                    groups.push((0, click, spans));
                }
            }

            // On a session row Enter and Tab are complements: `default_attach_mode` routes
            // Enter to live-send or tmux attach and Tab does the other, so both labels resolve
            // here and can never advertise the same action. Acp rows ignore the setting and
            // keep the plain "Attach" label. The Suggested row takes both keys into its pane,
            // so it advertises only Enter and the hints never repeat a label. Mirrors
            // `HelpOverlay`'s wording.
            let on_suggested = self.on_suggested_row();
            let (enter_action_text, tab_action_text) = match self.flat_items.get(self.cursor) {
                Some(Item::Group {
                    collapsed: true, ..
                }) => (Some("Expand"), None),
                Some(Item::Group {
                    collapsed: false, ..
                }) => (Some("Collapse"), None),
                Some(Item::Session { id, .. }) => {
                    if self
                        .get_instance(id)
                        .is_some_and(|inst| inst.is_structured())
                    {
                        (Some("Attach"), None)
                    } else if matches!(
                        self.default_attach_mode(id),
                        Some(crate::session::AttachMode::LiveSend)
                    ) {
                        (Some("Live"), Some("Attach"))
                    } else {
                        (Some("Attach"), Some("Live"))
                    }
                }
                Some(Item::Suggested { .. }) => (Some("Browse"), None),
                None => (None, None),
            };
            // After another window took live control: its status, then the key that takes
            // control back. Only live entry claims the size lock; a full-screen attach doesn't.
            let takeover = self
                .live_takeover
                .as_ref()
                .filter(|taken| self.selected_session.as_deref() == Some(taken.session_id.as_str()))
                .map(|taken| taken.taker);
            let live_key = takeover.and_then(|taker| {
                groups.push((
                    0,
                    None,
                    vec![Span::styled(
                        taker.label(),
                        Style::default().fg(theme.text).bold(),
                    )],
                ));
                // No key hint where neither key enters live mode; the row's hints stay.
                let (click, key) = match self.live_key(self.selected_session.as_deref()?)? {
                    live_send::LiveKey::Tab => (
                        ktab,
                        super::bindings::label(ActionId::ActivateAlt, strict).replace("Ctrl+", "^"),
                    ),
                    live_send::LiveKey::Enter => (kenter, enter_label.clone()),
                };
                click?;
                groups.push((0, click, mk(&key, "take control")));
                Some(click)
            });
            if let (Some(enter_action_text), Some(_)) = (enter_action_text, kenter) {
                if live_key != Some(kenter) {
                    groups.push((0, kenter, mk(&enter_label, enter_action_text)));
                }
            }
            if let (Some(tab_action_text), Some(_)) = (tab_action_text, ktab) {
                if live_key != Some(ktab) {
                    groups.push((2, ktab, mk(&tab_label, tab_action_text)));
                }
            }

            // The Suggested row is not a session: view, tool and group keys do not apply.
            if !on_suggested {
                let (click, key) = bound(ActionId::ToggleView);
                groups.push((2, click, mk(&key, "View")));
                if matches!(self.view_mode, ViewMode::Tool(_)) {
                    let (click, key) = bound(ActionId::ToolPicker);
                    groups.push((1, click, mk(&key, "Back")));
                } else if self.has_tool_targets() {
                    let (click, key) = bound(ActionId::ToolPicker);
                    groups.push((2, click, mk(&key, "Tools")));
                }
                let (click, key) = bound(ActionId::GroupBy);
                groups.push((3, click, mk(&key, "Group")));
            }

            // c: container/host toggle hint for sandboxed sessions in Terminal view
            if self.view_mode == ViewMode::Terminal {
                if let Some(id) = &self.selected_session {
                    if let Some(inst) = self.get_instance(id) {
                        if inst.is_sandboxed() {
                            let (click, key) = bound(ActionId::ToggleContainer);
                            groups.push((4, click, mk(&key, "Mode")));
                        }
                    }
                }
            }

            // New session: while a committed search claims a New chord for cycling, advertise
            // one it leaves free, else new-from-selection (Shift+N by default), which still
            // creates (#3038) but only from a selected session or group.
            let new_key = |id| {
                let shadow = committed_search.then_some(ActionId::SearchNext);
                super::bindings::key_event_unshadowed(id, shadow, strict)
            };
            let has_selection = self.selected_session.is_some() || self.selected_group.is_some();
            let new = new_key(ActionId::NewSession).or_else(|| {
                has_selection
                    .then(|| new_key(ActionId::NewFromSelection))
                    .flatten()
            });
            if let Some((event, label)) = new {
                groups.push((1, Some(event), mk(&label.replace("Ctrl+", "^"), "New")));
            }

            // Priority 1 is the core daily workflow (new, message, the web dashboard), which
            // survives the greedy pack at ~80 cols; del stays at p3 and can drop first.
            if self.selected_session.is_some() {
                let (click, key) = bound(ActionId::SendMessage);
                groups.push((1, click, mk(&key, "Msg")));
            }
            if !self.flat_items.is_empty() && !on_suggested {
                let (click, key) = bound(ActionId::Delete);
                groups.push((3, click, mk(&key, "Del")));
            }
            if self.selected_session.is_some() {
                let (click, key) = bound(ActionId::ToggleSnooze);
                groups.push((1, click, mk(&key, "Snooze")));
                let (click, key) = bound(ActionId::TogglePin);
                groups.push((2, click, mk(&key, "Pin")));
            }

            // Committed-search cue: search-next cycles matches and `Esc` clears (#3038). The
            // `[i/N]` counter lives on the search bar, so it isn't duplicated here. Priority 0
            // so it survives the pack; clicking it cycles to the next match, or clears the
            // search when search-next is unbound.
            if committed_search {
                let (click, key) = bound(ActionId::SearchNext);
                let mut hint = Vec::new();
                if click.is_some() {
                    hint.push(Span::styled(key, key_style));
                    hint.push(Span::styled(" next ", desc_style));
                }
                hint.push(Span::styled("Esc", key_style));
                hint.push(Span::styled(" clear", desc_style));
                let esc = Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                groups.push((0, click.or(esc), hint));
            }

            let (click, key) = bound(ActionId::SearchStart);
            groups.push((4, click, mk_key(&key)));
            if !on_suggested {
                let (click, key) = bound(ActionId::Diff);
                groups.push((4, click, mk(&key, "Diff")));
            }
            // The R entry carries one state: a Daemon problem or limit, else the Web dashboard.
            let attention = self.daemon_attention();
            if attention.is_some() || !super::input::web_plugin_disabled() {
                let (click, key) = bound(ActionId::Serve);
                let (priority, spans) =
                    runtime_footer_entry(attention, &key, self.serve_running, theme);
                serving_status = (priority == 0).then_some(groups.len());
                groups.push((priority, click, spans));
            }
            let (click, key) = bound(ActionId::OpenCommandPalette);
            groups.push((1, click, mk(&key, "Cmds")));
            let (click, key) = bound(ActionId::Help);
            groups.push((0, click, mk_key(&key)));
        } else {
            let focused = self.retained_reader_focused();
            if focused {
                groups.push((
                    0,
                    Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                    mk("Esc", "Sessions"),
                ));
            } else {
                if kenter.is_some() {
                    groups.push((0, kenter, mk(&enter_label, "Read")));
                }
                let (click, key) = bound(ActionId::ToggleArchive);
                groups.push((0, click, mk(&key, "Restore")));
                let (click, key) = bound(ActionId::Delete);
                groups.push((1, click, mk(&key, "Delete permanently")));
            }
            if !self.system_health_open {
                let (up, down) = if focused {
                    (
                        (
                            Some(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
                            "PgUp".into(),
                        ),
                        (
                            Some(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
                            "PgDn".into(),
                        ),
                    )
                } else {
                    (
                        bound(ActionId::PreviewScrollUp),
                        bound(ActionId::PreviewScrollDown),
                    )
                };
                groups.push((1, up.0, mk(&up.1, "Earlier")));
                groups.push((1, down.0, mk(&down.1, "Later")));
                groups.push((2, None, mk("Drag", "Copy")));
            }
        }

        let badge_bg = if self.tips_badge_hovered {
            theme.session_selection
        } else {
            theme.selection
        };
        let tips_index = (self.tips_unseen > 0).then(|| {
            let index = groups.len();
            groups.push((
                2,
                None,
                vec![Span::styled(
                    format!(" \u{1f4a1} {} tips ", self.tips_unseen),
                    Style::default().fg(theme.accent).bold().bg(badge_bg),
                )],
            ));
            index
        });

        let pull_badge = self.hidden_pull_badge(theme).map(|badge| {
            groups.push((0, None, vec![badge]));
            groups.len() - 1
        });

        // Pack shortcuts and optional Tips by priority within the runtime status boundary.
        // Widths and separators use display cells, matching the painted click rectangles.
        let mut widths: Vec<usize> = groups
            .iter()
            .map(|(_, _, g)| g.iter().map(|s| s.width()).sum::<usize>())
            .collect();
        let compact_badge_width = unicode_width::UnicodeWidthStr::width("\u{1f4a1}");
        let avail = (area.width as usize).saturating_sub(1);

        let mut order: Vec<usize> = (0..groups.len()).collect();
        // A hidden pull's badge, its only progress, then the running server status pack before
        // other priority-0 groups, so they are the last to drop.
        order.sort_by_key(|&i| {
            (
                groups[i].0,
                Some(i) != pull_badge,
                Some(i) != serving_status,
            )
        });

        let mut keep = vec![false; groups.len()];
        let mut used = 0usize;
        let mut count = 0usize;
        let mut compact_tips = false;
        for i in order {
            if Some(i) == tips_index {
                if used + widths[i] <= avail {
                    keep[i] = true;
                    used += widths[i];
                } else if used + compact_badge_width <= avail {
                    keep[i] = true;
                    compact_tips = true;
                    widths[i] = compact_badge_width;
                    used += compact_badge_width;
                }
                continue;
            }
            let sep = if count == 0 { 0 } else { 3 };
            if used + widths[i] + sep <= avail {
                keep[i] = true;
                used += widths[i] + sep;
                count += 1;
            }
        }
        let badge_width = tips_index.map(|i| widths[i] as u16).unwrap_or(0);

        // Inverted-chip highlight for the button under the pointer, matching
        // the LIVE chip's fg/bg swap so hover reads as "this is clickable".
        let hover_style = Style::default()
            .fg(theme.background)
            .bg(theme.accent)
            .bold();

        let mut spans: Vec<Span> = vec![Span::raw(" ")];
        let mut first = true;
        // Column of the next span; starts past the leading space margin. Used
        // to record each clickable button's hit rect as it's laid out.
        let mut col = area.x.saturating_add(1);
        let mut badge_line = None;
        for (i, (_, key, mut group)) in groups.into_iter().enumerate() {
            if !keep[i] {
                continue;
            }
            if Some(i) == tips_index {
                if compact_tips {
                    group[0].content = "\u{1f4a1}".into();
                }
                badge_line = Some(Line::from(group));
                continue;
            }
            if !first {
                spans.push(Span::styled(" · ", sep_style));
                col = col.saturating_add(3);
            }
            let width = widths[i] as u16;
            match key {
                Some(key) => {
                    self.footer_buttons.push((
                        key,
                        Rect {
                            x: col,
                            y: area.y,
                            width,
                            height: area.height,
                        },
                    ));
                    if self.footer_hover == Some(key) {
                        for s in group {
                            spans.push(Span::styled(s.content, hover_style));
                        }
                    } else {
                        spans.extend(group);
                    }
                }
                None => spans.extend(group),
            }
            col = col.saturating_add(width);
            first = false;
        }

        let status = Paragraph::new(Line::from(spans)).style(Style::default().bg(theme.selection));
        frame.render_widget(status, area);

        if let Some(line) = badge_line {
            let rect = Rect {
                x: area.right().saturating_sub(badge_width),
                y: area.y,
                width: badge_width,
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(line).style(Style::default().bg(badge_bg)),
                rect,
            );
            self.tips_badge_rect = Some(rect);
        }
    }

    fn render_update_bar(&self, frame: &mut Frame, area: Rect, theme: &Theme, bar: UpdateBar<'_>) {
        let update_style = Style::default().fg(theme.waiting).bold();
        // Pull the keys from the binding registry so these hints can't drift from the
        // dispatcher.
        let update_key = super::bindings::label(ActionId::Update, self.strict_hotkeys);
        let dismiss_key =
            super::bindings::label(ActionId::DismissUpdateBanner, self.strict_hotkeys);
        let text = match bar {
            UpdateBar::CancelPrompt => format!(
                " Press y within {} s to cancel the download. To keep going, press any other key.",
                crate::tui::image_pull::CANCEL_CONFIRM_TTL.as_secs()
            ),
            UpdateBar::Status(s) => format!(" {s}  [{dismiss_key}] dismiss"),
            UpdateBar::Pull(line) => {
                use super::update_bar::PullTone;
                let color = match line.tone() {
                    PullTone::Brand => theme.accent,
                    PullTone::Success => theme.running,
                    PullTone::Error => theme.error,
                    PullTone::Plain => theme.text,
                };
                let spinner = spinners::dots()
                    .set_interval(Duration::from_millis(220))
                    .current_frame();
                let text = line.text(area.width, self.strict_hotkeys, spinner);
                let bar = Paragraph::new(Line::from(Span::styled(
                    text,
                    Style::default().fg(color).bold(),
                )))
                .style(Style::default().bg(theme.selection));
                frame.render_widget(bar, area);
                return;
            }
            UpdateBar::Live(s) => format!(" {s}"),
            // Reassure users (#2220) that updating never tears down running sessions.
            // Kept after the keys so the action hints stay visible on narrow terminals.
            UpdateBar::AppUpdate(info) => format!(
                " update available {} → {}  [{update_key}] update  [{dismiss_key}] dismiss  ·  running sessions stay safe",
                info.current_version, info.latest_version
            ),
            // The pull key is the Update binding: this line only shows with no AoE update pending.
            UpdateBar::ImageUpdate(_) => {
                format!(" sandbox image update available  [{update_key}] pull  [{dismiss_key}] dismiss")
            }
        };
        let bar = Paragraph::new(Line::from(Span::styled(text, update_style)))
            .style(Style::default().bg(theme.selection));
        frame.render_widget(bar, area);
    }

    fn setting_notice_dismiss_spans(&self, theme: &Theme) -> Vec<Span<'static>> {
        let key = Style::default().fg(theme.accent).bold();
        if self.home_takes_char('.') {
            vec![Span::styled("dismiss", key)]
        } else {
            vec![
                Span::styled(".", key),
                Span::styled(" dismiss", Style::default().fg(theme.hint)),
            ]
        }
    }

    fn setting_notice_rows(&self, text: &str, width: u16) -> Vec<String> {
        let dismiss_width = if self.home_takes_char('.') {
            "dismiss"
        } else {
            ". dismiss"
        }
        .len();
        let beside_dismiss = (width as usize).saturating_sub(dismiss_width + 3);
        if beside_dismiss == 0 || rendered_width(text) <= beside_dismiss {
            return vec![text.to_string()];
        }
        let head = prefix_within_width(text, (width as usize).saturating_sub(2));
        match head.rfind(' ') {
            Some(split) => vec![text[..split].to_string(), text[split + 1..].to_string()],
            None => vec![text.to_string()],
        }
    }

    fn render_setting_notice(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        rows: &[String],
    ) {
        let row_style = Style::default().bg(theme.selection);
        let text_style = Style::default().fg(theme.text);
        let (last, above) = rows.split_last().expect("a notice has a row");
        for (i, row) in above.iter().enumerate() {
            let row_area = Rect::new(area.x, area.y + i as u16, area.width, 1).intersection(area);
            let line = Line::from(Span::styled(format!(" {row}"), text_style));
            frame.render_widget(Paragraph::new(line).style(row_style), row_area);
        }
        let area =
            Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1).intersection(area);
        let text = last.as_str();
        let dismiss = self.setting_notice_dismiss_spans(theme);
        let dismiss_width = (dismiss.iter().map(Span::width).sum::<usize>() as u16).min(area.width);
        let dismiss_x = area.right().saturating_sub(dismiss_width + 1).max(area.x);
        let dismiss_rect = Rect::new(dismiss_x, area.y, dismiss_width, 1).intersection(area);
        if !dismiss_rect.is_empty() {
            self.setting_notice_dismiss = Some(dismiss_rect);
        }

        let lead = (dismiss_x - area.x) as usize;
        let text = if lead == 0 {
            String::new()
        } else {
            format!(" {}", truncate_to_width(text, lead.saturating_sub(2)))
        };
        let gap = lead.saturating_sub(Span::raw(text.as_str()).width());
        let mut spans = vec![Span::styled(text, text_style), Span::raw(" ".repeat(gap))];
        spans.extend(dismiss);
        frame.render_widget(Paragraph::new(Line::from(spans)).style(row_style), area);
    }

    fn render_telemetry_ask(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let key = Style::default().fg(theme.accent).bold();
        let hint = Style::default().fg(theme.hint);
        // A key Home binds elsewhere is not offered; its label stays clickable.
        let answer = |c: char, label: &'static str| {
            if self.home_takes_char(c) {
                vec![Span::styled(label, key)]
            } else {
                vec![
                    Span::styled(c.to_string(), key),
                    Span::styled(format!(" {label}"), hint),
                ]
            }
        };
        let share = answer('+', "share");
        let separator = Span::styled(" · ", hint);
        let decline = answer('-', "no");
        let answers =
            share.iter().chain(&decline).map(Span::width).sum::<usize>() + separator.width();
        // A narrow row keeps both answers visible over the full question.
        let full = " Share anonymous usage counts? ";
        let text = if full.len() + answers <= area.width as usize {
            full
        } else {
            " Usage counts? "
        };
        let question = Span::styled(text, Style::default().fg(theme.text));

        let mut x = area.x.saturating_add(question.width() as u16);
        for (opt_in, spans) in [(true, &share[..]), (false, &decline[..])] {
            let width = spans.iter().map(Span::width).sum::<usize>() as u16;
            let rect = Rect {
                x,
                y: area.y,
                width,
                height: 1,
            }
            .intersection(area);
            if !rect.is_empty() {
                self.telemetry_ask_targets.push((opt_in, rect));
            }
            x = x.saturating_add(width + separator.width() as u16);
        }

        let mut spans = vec![question];
        spans.extend(share);
        spans.push(separator);
        spans.extend(decline);
        spans.push(Span::styled(
            "  ·  counts only, never prompts or paths",
            Style::default().fg(theme.dimmed),
        ));
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(theme.selection)),
            area,
        );
    }
}

pub(super) fn live_pane_origin(
    view: super::PreviewTextView,
    cursor: &crate::tmux::PaneCursor,
) -> (i32, i32) {
    let pane_top = view.total_lines as i32 - cursor.pane_height as i32 - view.first_line as i32;
    let (left, top) = cursor
        .composite_pane0
        .map_or((0, 0), |rect| (rect.left as i32, rect.top as i32));
    (
        view.pane.x as i32 + left,
        view.pane.y as i32 + pane_top + top,
    )
}

/// The footer's R entry: the Daemon's problem (red) or limit (dim) when it has one, else
/// the Web dashboard's status or hint ("API" in a build without the dashboard bundle). A
/// state is priority 0 and the hint 1, so a state is the last thing dropped at narrow widths.
fn runtime_footer_entry(
    attention: Option<crate::tui::dialogs::DaemonAttention>,
    key: &str,
    running: bool,
    theme: &Theme,
) -> (u8, Vec<Span<'static>>) {
    let what = if cfg!(feature = "web") { "Web" } else { "API" };
    let key = Span::styled(format!("{key} "), Style::default().fg(theme.accent).bold());
    if let Some(attention) = attention {
        let color = if attention.is_problem() {
            theme.error
        } else {
            theme.dimmed
        };
        let status = Span::styled(
            format!("\u{25CF} {}", attention.footer_label()),
            Style::default().fg(color).bold(),
        );
        return (0, vec![key, status]);
    }
    if running {
        let status = Span::styled(
            format!("\u{25CF} {what}"),
            Style::default().fg(theme.running).bold(),
        );
        (0, vec![key, status])
    } else {
        (
            1,
            vec![key, Span::styled(what, Style::default().fg(theme.dimmed))],
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_r_entry_shows_one_state_a_daemon_problem_first_then_a_limit_then_web() {
        use crate::tui::dialogs::DaemonAttention as A;
        let theme = crate::tui::styles::load_theme("empire");
        let what = if cfg!(feature = "web") { "Web" } else { "API" };
        // (Daemon attention, Web served, strict, priority, text, label colour)
        let cases = [
            (None, false, false, 1, format!("R {what}"), theme.dimmed),
            (None, false, true, 1, format!("^R {what}"), theme.dimmed),
            (
                None,
                true,
                false,
                0,
                format!("R \u{25CF} {what}"),
                theme.running,
            ),
            (
                None,
                true,
                true,
                0,
                format!("^R \u{25CF} {what}"),
                theme.running,
            ),
            // A problem is red and replaces even a running dashboard's status. An offline
            // Daemon never reaches the footer: Connections takes over the home screen.
            (
                Some(A::OutcomeUnknown),
                true,
                false,
                0,
                "R \u{25CF} Runtime outcome unknown".into(),
                theme.error,
            ),
            // A limit stays visible but dim, so a refused key isn't a mystery.
            (
                Some(A::ReadOnly),
                true,
                false,
                0,
                "R \u{25CF} Unavailable".into(),
                theme.dimmed,
            ),
            (
                Some(A::NativeUnavailable),
                false,
                true,
                0,
                "^R \u{25CF} Native unavailable".into(),
                theme.dimmed,
            ),
        ];
        for (attention, running, strict, priority, text, color) in cases {
            let key = if strict { "^R" } else { "R" };
            let (p, spans) = runtime_footer_entry(attention, key, running, &theme);
            let rendered: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!((p, rendered.as_str()), (priority, text.as_str()));
            assert_eq!(spans.last().and_then(|s| s.style.fg), Some(color), "{text}");
        }
    }

    #[test]
    fn live_resize_failure_retries_only_after_backoff() {
        let now = Instant::now();
        let mut retry_at = None;

        assert!(!live_resize_retry_due(&mut retry_at, true, now));
        assert_eq!(retry_at, Some(now + LIVE_SEND_RESIZE_RETRY_DELAY));
        assert!(!live_resize_retry_due(
            &mut retry_at,
            false,
            now + LIVE_SEND_RESIZE_RETRY_DELAY - Duration::from_millis(1),
        ));
        assert!(live_resize_retry_due(
            &mut retry_at,
            false,
            now + LIVE_SEND_RESIZE_RETRY_DELAY,
        ));
        assert_eq!(retry_at, None);
    }

    // The preview split geometry is owned by `preview::PreviewLayout`, tested alongside
    // it; the render-side regression is covered by
    // `preview_visible_rows_equal_output_area_with_info_shown` in `home/tests/keys_and_nav.rs`.

    /// A preview worker gets the full shared tmux deadline plus grace before
    /// replacement, and the unchanged-observation timestamp must not slide on each render
    /// or a stalled worker stays trusted forever.
    #[test]
    fn worker_stall_detection_honors_deadline_and_progress() {
        let t0 = std::time::Instant::now();
        let timeout = crate::tmux::TMUX_COMMAND_TIMEOUT.saturating_add(WORKER_STALL_GRACE);
        let before = t0 + timeout - std::time::Duration::from_millis(1);
        let at = t0 + timeout;

        assert_eq!(worker_stalled_step(7, None, t0), (false, Some((7, t0))));
        assert_eq!(
            worker_stalled_step(8, Some((7, t0)), before),
            (false, Some((8, before)))
        );
        assert_eq!(
            worker_stalled_step(7, Some((7, t0)), before),
            (false, Some((7, t0)))
        );
        assert_eq!(
            worker_stalled_step(7, Some((7, t0)), at),
            (true, Some((7, t0)))
        );
    }
    fn pane_cursor(x: u16, y: u16, visible: bool, pane_height: u16) -> crate::tmux::PaneCursor {
        crate::tmux::PaneCursor {
            x,
            y,
            visible,
            pane_height,
            history_size: 0,
            pane_width: 0,
            alternate_on: false,
            mouse_tracking: false,
            mouse_sgr: false,
            mouse_all: false,
            position_reliable: true,
            composite_pane0: None,
        }
    }

    fn geo(id: &str, cols: u16, rows: u16) -> (String, u16, u16) {
        (id.to_string(), cols, rows)
    }

    #[test]
    fn passive_resize_arms_before_firing() {
        // A geometry change resizes only on its second consecutive sighting.
        let synced = geo("a", 141, 43);
        let want = geo("a", 141, 40);
        assert_eq!(
            passive_resize_step(&want, Some(&synced), None),
            PassiveResizeStep::Arm,
        );
        assert_eq!(
            passive_resize_step(&want, Some(&synced), Some(&want)),
            PassiveResizeStep::Fire,
        );
    }

    #[test]
    fn passive_resize_refires_while_unsynced() {
        // A Fire whose tmux-side resize couldn't happen (session not started, or an
        // active size owner) leaves synced empty and pending armed, so the next refresh
        // fires again instead of re-arming.
        let want = geo("a", 141, 43);
        assert_eq!(
            passive_resize_step(&want, None, Some(&want)),
            PassiveResizeStep::Fire,
        );
    }

    #[test]
    fn passive_resize_session_switch_rearms() {
        // Selecting a different session is a new geometry key: it must go
        // through Arm again rather than firing against the stale pending.
        let pending = geo("a", 141, 43);
        let want = geo("b", 141, 43);
        assert_eq!(
            passive_resize_step(&want, None, Some(&pending)),
            PassiveResizeStep::Arm,
        );
    }

    #[test]
    fn fleet_passive_step_dedups_per_session() {
        let want = (120, 40);
        let other = (100, 30);
        let cases = [
            // Fresh session: hand it to the worker.
            (None, None, None, FleetPassiveStep::Queue),
            // Pane already matches: leave it alone.
            (Some(want), None, None, FleetPassiveStep::Skip),
            // The worker declined this exact geometry (attached, owned, or
            // missing): no retry until the fleet epoch changes.
            (None, Some(want), None, FleetPassiveStep::Skip),
            // Already handed to the worker: wait for its completion.
            (None, None, Some(want), FleetPassiveStep::Skip),
            // A decline for a different geometry does not block the new want.
            (None, Some(other), None, FleetPassiveStep::Queue),
            // A queued different geometry is superseded (the queue keeps only
            // the latest intent per session).
            (Some(other), None, Some(other), FleetPassiveStep::Queue),
        ];
        for (synced, declined, queued, expect) in cases {
            assert_eq!(
                fleet_passive_step(want, synced, declined, queued),
                expect,
                "synced={synced:?} declined={declined:?} queued={queued:?}"
            );
        }
    }

    #[test]
    fn passive_synced_contradiction_requires_a_fresher_mismatch() {
        let adopted_at = Instant::now();
        let synced = crate::tui::home::PassiveSynced {
            cols: 141,
            rows: 43,
            window_rows: 44,
            adopted_at,
        };
        let newer = adopted_at + Duration::from_millis(1);
        let older = adopted_at - Duration::from_millis(1);
        assert!(passive_synced_contradicted(&synced, (200, 50), newer));
        assert!(
            !passive_synced_contradicted(&synced, (141, 44), newer),
            "an observation matching the applied window size is not a contradiction"
        );
        assert!(
            !passive_synced_contradicted(&synced, (200, 50), older),
            "a snapshot that may predate our own resize must not invalidate"
        );
    }

    #[test]
    fn live_cursor_maps_single_and_composited_origins() {
        let output = Rect::new(40, 5, 80, 24);

        // Steady-state single pane: the origin and anchoring delta are zero.
        let single = map_live_preview_cursor(output, 24, 200, pane_cursor(3, 2, true, 24));
        assert_eq!(single, Some(Position::new(43, 7)));

        // A top border row makes the composite one row taller than the visible output and
        // shifts pane 0 down; the anchoring delta clips that row, and pane 0's origin puts
        // the pane-relative cursor back on the text.
        let mut split = pane_cursor(3, 2, true, 25);
        split.composite_pane0 = Some(crate::tmux::PaneGeom {
            left: 1,
            top: 1,
            width: 79,
            height: 24,
        });
        let composited = map_live_preview_cursor(output, 24, 200, split);
        assert_eq!(composited, Some(Position::new(44, 7)));
    }

    #[test]
    fn live_cursor_anchored_to_bottom_when_pane_taller_than_output() {
        // Pane is 24 rows with only 10 visible, so the capture overflows and its bottom
        // 10 pin to the output: a cursor on the last screen row lands on the output's last
        // row, and one in the clipped top maps out and drops.
        let output = Rect::new(0, 0, 80, 10);
        assert_eq!(
            map_live_preview_cursor(output, 10, 100, pane_cursor(0, 23, true, 24)),
            Some(Position::new(0, 9)),
        );
        assert_eq!(
            map_live_preview_cursor(output, 10, 100, pane_cursor(0, 5, true, 24)),
            None,
        );
    }

    #[test]
    fn live_cursor_tracks_top_anchored_short_capture() {
        // #2742: the pane is a row shorter than the output and its capture does not
        // overflow, so the renderer paints from the top and the cursor must anchor there
        // too, not to `visible_rows`, or it paints a row below the typed text.
        let output = Rect::new(0, 0, 80, 24);
        // 23-row alt-screen pane, capture is exactly its 23 lines (no scrollback
        // to overflow the 24-row output). Cursor on the pane's last row (y=22).
        let short = pane_cursor(5, 22, true, 23);
        assert_eq!(
            map_live_preview_cursor(output, 24, 23, short),
            Some(Position::new(5, 22)),
            "top-anchored capture must not drift the cursor down a row",
        );
        // The buggy formula (`visible_rows - pane_height`) would place it at
        // row 23; assert the fix does not.
        assert_ne!(
            map_live_preview_cursor(output, 24, 23, short),
            Some(Position::new(5, 23)),
        );
        // Cursor on the pane's top row lands on the output's top row.
        assert_eq!(
            map_live_preview_cursor(output, 24, 23, pane_cursor(0, 0, true, 23)),
            Some(Position::new(0, 0)),
        );
    }

    #[test]
    fn live_cursor_hidden_or_out_of_bounds_paints_nothing() {
        let output = Rect::new(0, 0, 80, 24);
        // DECTCEM-hidden cursor: nothing to paint.
        assert_eq!(
            map_live_preview_cursor(output, 24, 200, pane_cursor(3, 2, false, 24)),
            None,
        );
        // Column past the output width is dropped rather than clamped.
        assert_eq!(
            map_live_preview_cursor(output, 24, 200, pane_cursor(80, 2, true, 24)),
            None,
        );
    }

    #[test]
    fn selected_row_style_keeps_readable_fg_and_falls_back_to_text() {
        let mut theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let fg = |style: Style, theme: &Theme| selected_row_style(style, theme).fg;
        assert_eq!(
            fg(Style::default().fg(theme.running), &theme),
            Some(theme.running),
            "a readable status color survives selection"
        );
        assert_eq!(fg(Style::default(), &theme), Some(theme.text));
        theme.dimmed = theme.session_selection;
        assert_eq!(
            fg(Style::default().fg(theme.dimmed), &theme),
            Some(theme.text),
            "a color that clashes with the selection falls back to text"
        );
    }

    #[test]
    fn compose_list_title_cases() {
        use crate::session::config::GroupByMode::{Group, Project};
        use crate::session::config::SortOrder::{Custom, Name, Newest};
        // Repository and Custom are the defaults and add no suffix; the profile tag shows only
        // while a profile filter is active.
        let cases = [
            ("aoe", None, Project, Custom, false, " aoe "),
            (
                "aoe",
                Some("my-profile"),
                Project,
                Custom,
                false,
                " aoe [my-profile] ",
            ),
            ("aoe", None, Group, Custom, false, " aoe · groups "),
            ("aoe", None, Project, Name, false, " aoe · name "),
            ("aoe", None, Project, Newest, false, " aoe · newest first "),
            ("aoe", None, Group, Name, false, " aoe · groups · name "),
            (
                "Terminals",
                Some("work"),
                Group,
                Name,
                false,
                " Terminals [work] · groups · name ",
            ),
            // A web plugin sort names the sort this view keeps, the default included.
            (
                "aoe",
                None,
                Project,
                Custom,
                true,
                " aoe · custom (plugin sort on web) ",
            ),
            (
                "aoe",
                None,
                Group,
                Name,
                true,
                " aoe · groups · name (plugin sort on web) ",
            ),
        ];
        for (prefix, profile, group_by, sort, plugin, expected) in cases {
            assert_eq!(
                compose_list_title(prefix, profile, group_by, sort, plugin),
                expected,
                "{prefix} {profile:?} {group_by:?} {sort:?}"
            );
        }
    }

    #[test]
    fn profile_short_code_takes_initials_or_a_prefix() {
        for (profile, expected) in [
            ("forit-backup", "fb"),
            ("pivot-main", "pm"),
            ("connect_airlines-work", "caw"),
            ("Forit_Backup", "fb"),
            ("default", "def"),
            ("ForIT", "for"),
            ("a-b-c-d-e-f", "abcd"),
            ("--foo--", "foo"),
            ("", ""),
        ] {
            assert_eq!(profile_short_code(profile), expected, "{profile:?}");
        }
    }

    #[test]
    fn profile_short_code_keeps_short_lead_segment_whole() {
        assert_eq!(profile_short_code("gna-main"), "gnam");
        assert_eq!(profile_short_code("bsc-main"), "bscm");
        assert_eq!(profile_short_code("bso-main"), "bsom");
        assert_eq!(profile_short_code("RAS-Main"), "rasm");
        assert_eq!(profile_short_code("aoe-fiw"), "aoef");
        assert_eq!(profile_short_code("wma-work"), "wmaw");
        assert_eq!(profile_short_code("p9-main"), "p9m");
        assert_eq!(profile_short_code("bp-main"), "bpm");
    }

    /// The four-cell cap is enforced after lowercasing and by display width: `İ`
    /// lowercases to two scalars in one cell and `界` is one scalar in two cells.
    #[test]
    fn profile_short_code_caps_by_display_width_after_lowercasing() {
        use unicode_width::UnicodeWidthStr;
        let expanded = profile_short_code("İab-main");
        assert_eq!(expanded, "i\u{307}abm");
        assert_eq!(expanded.width(), 4);
        assert_eq!(profile_short_code("界界界-main"), "界界");
        assert_eq!(profile_short_code("界界界-main").width(), 4);
        assert_eq!(profile_short_code("界-main"), "界m");
        assert_eq!(profile_short_code("x界-main"), "x界m");
        assert_eq!(profile_short_code("界界界界"), "界界");
        for name in ["İİİİ-main", "界界界界-main", "İ界-x-y-z", "ÀÉÎ-main"] {
            assert!(
                profile_short_code(name).width() <= 4,
                "{name:?} -> {:?} exceeds four cells",
                profile_short_code(name)
            );
        }
    }

    /// `UnicodeWidthChar` is not additive across an emoji sequence: `♥` plus VS16
    /// measures 1 + 0 per scalar but 2 as a string, and a skin tone measures 2 alone but 0
    /// once joined. The cap must measure grapheme-aligned prefixes as a string, the way
    /// `RowTag::rendered()` does.
    #[test]
    fn profile_short_code_measures_width_across_grapheme_clusters() {
        use unicode_width::UnicodeWidthStr;
        // Per-scalar sum admits `a` (1 + 0 + 2 + 1 = 4) but the string is 5 cells.
        assert_eq!(
            profile_short_code("\u{2665}\u{fe0f}界-a"),
            "\u{2665}\u{fe0f}界"
        );
        // Per-scalar sum (2 + 2) rejects `m`, yet `🤝🏽m` is 3 cells.
        assert_eq!(
            profile_short_code("\u{1f91d}\u{1f3fd}-main"),
            "\u{1f91d}\u{1f3fd}m"
        );
        // A segment's initial is its first cluster, so the VS16 that keeps
        // the heart in emoji presentation travels with it.
        assert_eq!(
            profile_short_code("x-\u{2665}\u{fe0f}"),
            "x\u{2665}\u{fe0f}"
        );
        for name in [
            "\u{2665}\u{fe0f}\u{2665}\u{fe0f}\u{2665}\u{fe0f}",
            "\u{1f91d}\u{1f3fd}-a-b-c-d",
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}-main",
            "क्ष-main",
        ] {
            let code = profile_short_code(name);
            assert!(
                code.width() <= 4,
                "{name:?} -> {code:?} is {} cells",
                code.width()
            );
        }
    }

    #[test]
    fn format_relative_age_buckets() {
        let now = Timestamp::now();
        let cases = [
            (None, ""),
            (Some(now + crate::time::Duration::hours(1)), "<1m"),
            (Some(now - crate::time::Duration::seconds(30)), "<1m"),
            (Some(now - crate::time::Duration::minutes(5)), "5m"),
            (Some(now - crate::time::Duration::hours(3)), "3h"),
            (Some(now - crate::time::Duration::days(7)), "7d"),
            (Some(now - crate::time::Duration::days(60)), "2mo"),
        ];
        for (ts, expected) in cases {
            assert_eq!(format_relative_age(ts), expected, "{ts:?}");
        }
    }

    #[test]
    fn capture_window_clamps_scroll_and_detects_cache_overrun() {
        // Content that exactly fills a 40-row pane leaves nothing to scroll back (deriving
        // `area_height - 1` once left a phantom max offset of 1 and stalled live-follow a
        // row early); extra captured lines are real scrollback that larger offsets clamp to.
        for (offset, captured, visible, expected) in [
            (1, 40, 40, 0),
            (5, 40, 40, 0),
            (10, 60, 40, 10),
            (50, 60, 40, 20),
        ] {
            assert_eq!(
                clamp_scroll_to_capture(offset, captured, visible),
                expected,
                "offset={offset} captured={captured} visible={visible}"
            );
        }
        // A 60-line cache at height 30 covers scroll until `height + scroll + BUFFER`
        // exceeds it; an empty cache always recaptures.
        for (captured, scroll, expected) in [
            (60, 0, false),
            (60, 3, false),
            (60, 9, false),
            (60, 20, true),
            (0, 0, true),
        ] {
            assert_eq!(
                scroll_exceeds_cache(captured, 30, scroll),
                expected,
                "captured={captured} scroll={scroll}"
            );
        }
    }

    #[test]
    fn capture_lines_for_captures_full_scrollback_while_reading() {
        // A non-zero offset within the baseline switches to the wide reading window, so
        // the snapshot spans the whole scrollback and is captured once instead of
        // re-anchoring to the live edge each notch.
        let baseline = 30 + READING_CAPTURE_LINES as usize + CAPTURE_BUFFER as usize;
        assert_eq!(capture_lines_for(30, 1), baseline);
        assert_eq!(capture_lines_for(30, 200), baseline);
        // Past the baseline the window grows with the offset, so a pane whose
        // history-limit exceeds READING_CAPTURE_LINES stays readable to its top.
        let deep = READING_CAPTURE_LINES as usize + 3000;
        assert_eq!(
            capture_lines_for(30, deep as u16),
            30 + deep + CAPTURE_BUFFER as usize
        );
    }

    #[test]
    fn preview_frozen_while_reading_or_selecting() {
        // Live edge, no selection: follow live output.
        assert!(!preview_frozen(0, false));
        // Scrolled off the live edge: hold the snapshot so streaming output
        // can't yank the read position.
        assert!(preview_frozen(1, false));
        // Selection in flight at the live edge: hold so the drag anchors
        // (or a finalized highlight) don't slide off their text.
        assert!(preview_frozen(0, true));
        assert!(preview_frozen(5, true));
    }

    #[test]
    fn capture_lines_for_grows_without_overflow() {
        // usize arithmetic: an extreme offset extends the window past u16
        // without wrapping (u16::MAX height + u16::MAX depth + buffer).
        assert_eq!(
            capture_lines_for(u16::MAX, u16::MAX),
            u16::MAX as usize * 2 + CAPTURE_BUFFER as usize
        );
    }

    #[test]
    fn capture_is_exhausted_only_when_short_and_nonempty() {
        // capture_lines_for(48, 0) = 68, and an alternate-screen agent yields exactly its
        // 48 visible rows: fewer than requested means exhausted, so the live gate must not
        // treat it as stale and fork a capture every frame.
        let requested = capture_lines_for(48, 0);
        assert_eq!(requested, 68);
        assert!(capture_is_exhausted(48, requested));
        // A main-screen pane returns the full requested window: not exhausted.
        assert!(!capture_is_exhausted(68, requested));
        // Cold cache (zero lines) is not an exhausted pane; it must still capture.
        assert!(!capture_is_exhausted(0, requested));
    }

    // -- activity_column_padding ------------------------------------------------------
    //
    // The column lives at `list_width - badge_width - SLOT - MARGIN`; `pad_len` goes
    // between the row prefix and the column, and None hides the column so the title is
    // not clipped.

    #[test]
    fn split_preview_rects_cases() {
        let at = |height| Rect::new(0, 3, 50, height);
        assert_eq!(split_preview_rects(at(12), 50), None);
        for (height, percent, agent, terminal) in [
            (13, 50, 6, 6),
            (14, 50, 7, 6),
            (41, 30, 28, 12),
            (21, 1, 14, 6),
            (21, 99, 6, 14),
        ] {
            let split = split_preview_rects(at(height), percent).unwrap();
            assert_eq!(split.agent.height, agent);
            assert_eq!(split.terminal.height, terminal);
            assert_eq!(split.divider.y, split.agent.bottom());
            assert_eq!(split.terminal.y, split.divider.bottom());
            assert_eq!(split.terminal.bottom(), at(height).bottom());
        }
    }

    #[test]
    fn activity_column_padding_cases() {
        // Trailing block = slot + badge + MARGIN(1). A badge that fits alone does not
        // keep the column: the badge has its own unconditional render path.
        let cases = [
            ("room to spare", 12, 35, 6, 0, Some(16)),
            ("exact fit", 13, 20, 6, 0, Some(0)),
            ("one column over", 14, 20, 6, 0, None),
            // No fixed 30-column floor: a narrow pane with room keeps the column.
            ("narrow pane", 8, 25, 6, 0, Some(10)),
            ("host badge", 10, 35, 6, 7, Some(11)),
            ("container badge", 10, 35, 6, 12, Some(6)),
            ("long title with badge", 20, 35, 6, 12, None),
            // Hidden age: the badge alone sits against the margin.
            ("hidden age with badge", 20, 35, 0, 12, Some(2)),
            ("prefix overflow saturates", usize::MAX, 1000, 6, 0, None),
        ];
        for (name, prefix, width, slot, badge, expected) in cases {
            assert_eq!(
                activity_column_padding(prefix, width, slot, badge),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn title_width_for_column_cases() {
        // (name, title, room, tag, trailing, expected); MIN_TITLE_CELLS is 8.
        let cases = [
            ("fits beside column", 10, 25, 0, 7, (10, true)),
            ("shortened to keep column", 20, 25, 0, 7, (18, false)),
            ("too narrow, column dropped", 20, 14, 0, 7, (14, false)),
            ("short title keeps column", 5, 12, 0, 7, (5, true)),
            ("no room", 5, 0, 0, 7, (0, false)),
            ("fits beside tag and column", 10, 40, 16, 7, (10, true)),
            (
                "tag dropped before title shortens",
                20,
                30,
                16,
                7,
                (20, false),
            ),
            (
                "tag dropped, then title shortened",
                30,
                30,
                16,
                7,
                (23, false),
            ),
        ];
        for (name, title, room, tag, trailing, expected) in cases {
            assert_eq!(
                title_width_for_column(title, room, tag, trailing),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn row_age_only_on_resting_or_snoozed_rows() {
        let five_min_ago = Some(Timestamp::now() - crate::time::Duration::minutes(5));
        let mut inst = crate::session::Instance::new("a", "/tmp/a");
        inst.idle_entered_at = five_min_ago;
        inst.last_accessed_at = five_min_ago;
        for (status, expected) in [
            (Status::Idle, "5m"),
            (Status::Unknown, "5m"),
            (Status::Running, ""),
            (Status::Waiting, ""),
            (Status::Error, ""),
        ] {
            inst.status = status;
            assert_eq!(row_age(&inst), expected, "{status:?}");
        }
        inst.idle_entered_at = None;
        inst.status = Status::Idle;
        assert_eq!(row_age(&inst), "5m", "falls back to last access");

        inst.status = Status::Running;
        inst.snooze(30);
        assert!(!row_age(&inst).is_empty(), "snooze shows on a running row");
    }

    /// The bracketed tag must occupy `max_width + 2` cells as the renderer paints them:
    /// locked `ratatui-core` spends a cell on each halfwidth katakana dakuten (U+FF9E,
    /// U+FF9F) that `UnicodeWidthStr` scores at zero, so a string-width metric draws a
    /// nine-cell tag for `ｶﾞｻﾞﾊﾟ`. Asserting through a `Buffer` reads back real cells.
    #[test]
    fn row_tag_rendered_fits_the_fixed_width_contract_in_a_buffer() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::text::Line;
        for (content, max_width) in [("ｶﾞｻﾞﾊﾟ", 4), ("main", 4), ("界界界", 4), ("♥️", 4)]
        {
            let rendered = RowTag {
                content: content.into(),
                max_width,
            }
            .rendered();
            let total = (max_width + 8) as u16;
            let mut buffer = Buffer::empty(Rect::new(0, 0, total, 1));
            // `set_line` returns the column after the last painted cell.
            let (x, _) = buffer.set_line(0, 0, &Line::raw(rendered.clone()), total);
            assert_eq!(
                x as usize,
                max_width + 2,
                "{content}: painted {rendered:?} past the fixed-width contract"
            );
        }
    }

    #[test]
    fn row_tag_rendered_caps_wide_content_to_max_width() {
        let tag = RowTag {
            content: "界".repeat(12),
            max_width: BRANCH_TAG_WIDTH,
        };
        let rendered = tag.rendered();
        assert_eq!(
            rendered_width(&rendered),
            BRANCH_TAG_WIDTH + 2,
            "a wide branch name must cap at the tag contract, got {rendered:?}"
        );
    }

    #[test]
    fn branch_row_tag_is_dropped_when_it_repeats_the_title() {
        let mut inst = crate::session::Instance::new("feat/x", "/tmp/a");
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feat/x".into(),
            main_repo_path: "/tmp".into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        assert!(branch_row_tag(&inst).is_none());
        inst.title = "Teutons".into();
        assert_eq!(
            branch_row_tag(&inst).map(|tag| tag.content),
            Some("x".into())
        );
    }

    /// The repository count is what the workspace tag exists to carry, so the branch is
    /// cut in cells to leave room rather than filling the cap and pushing it off.
    #[test]
    fn workspace_branch_row_tag_counts_only_multiple_repositories() {
        let one = workspace_branch_row_tag("feat/solo", 1)
            .expect("branch tag")
            .rendered();
        assert!(one.starts_with("[solo") && !one.contains('+'), "{one:?}");
        let rendered = workspace_branch_row_tag(&"界".repeat(10), 2)
            .expect("a wide branch still yields a tag")
            .rendered();
        assert_eq!(rendered, "[界界界界界+2]");
        assert_eq!(rendered_width(&rendered), BRANCH_TAG_WIDTH + 2);
    }

    #[test]
    fn row_tag_rendered_keeps_grapheme_sequences_whole() {
        // VS16 sequence plus a wide glyph: the VS16 adds no cells and the
        // prefix measurement must not split the cluster or over-count it.
        let tag = RowTag {
            content: "\u{2665}\u{fe0f}界-a".to_string(),
            max_width: BRANCH_TAG_WIDTH,
        };
        let rendered = tag.rendered();
        assert!(
            rendered.contains('\u{2665}'),
            "the heart must survive grapheme-aligned truncation, got {rendered:?}"
        );
        assert_eq!(
            rendered_width(&rendered),
            BRANCH_TAG_WIDTH + 2,
            "got {rendered:?}"
        );

        // Skin-tone modifier: chars sum to 4 but the cluster is 2 cells, so
        // a per-char budget would drop the trailing "m" that actually fits.
        let tag = RowTag {
            content: "\u{1f91d}\u{1f3fd}m".to_string(),
            max_width: BRANCH_TAG_WIDTH,
        };
        assert!(
            tag.rendered().contains('m'),
            "the m fits in cells and must not be dropped"
        );
    }

    /// Padding is display-width-aware: a two-cell glyph counts as two.
    #[test]
    fn row_tag_rendered_pads_by_display_width() {
        let wide = RowTag {
            content: "界界".to_string(),
            max_width: 4,
        };
        assert_eq!(wide.rendered(), "[界界]");
        let one_wide = RowTag {
            content: "界m".to_string(),
            max_width: 4,
        };
        assert_eq!(one_wide.rendered(), "[界m ]");
        let combining = RowTag {
            content: "i\u{307}abm".to_string(),
            max_width: 4,
        };
        assert_eq!(combining.rendered(), "[i\u{307}abm]");
    }

    #[test]
    fn row_tag_rendered_pads_to_max_width() {
        let short = RowTag {
            content: "fb".to_string(),
            max_width: 4,
        };
        assert_eq!(short.rendered(), "[fb  ]");
        let exact = RowTag {
            content: "forb".to_string(),
            max_width: 4,
        };
        assert_eq!(exact.rendered(), "[forb]");
        let sb = RowTag {
            content: "sb".to_string(),
            max_width: 2,
        };
        assert_eq!(sb.rendered(), "[sb]");
    }
}

#[cfg(test)]
mod plugin_status_plan_tests {
    use super::plan_plugin_statuses;
    use crate::plugin::ui_state::{BadgePresentation, Tone};

    /// (name, budget, count, expected span list, expected width).
    type StatusPlanCase = (
        &'static str,
        usize,
        usize,
        Vec<(&'static str, Option<Tone>, usize)>,
        usize,
    );

    #[test]
    fn status_plan_respects_width_budgets() {
        let statuses = [
            ("plugin", "Open", Some(Tone::Success)),
            ("plugin", "CI", Some(Tone::Info)),
            ("plugin", "WIP", Some(Tone::Warn)),
        ];
        let cases: &[StatusPlanCase] = &[
            ("empty", 32, 0, vec![], 0),
            ("separator only", 1, 3, vec![], 0),
            ("narrow", 2, 1, vec![("Open", Some(Tone::Success), 1)], 2),
            ("exact", 5, 1, vec![("Open", Some(Tone::Success), 4)], 5),
            (
                "multiple",
                8,
                2,
                vec![
                    ("Open", Some(Tone::Success), 4),
                    ("CI", Some(Tone::Info), 2),
                ],
                8,
            ),
            (
                "truncated first",
                4,
                1,
                vec![("Open", Some(Tone::Success), 3)],
                4,
            ),
            (
                "truncated later",
                7,
                2,
                vec![
                    ("Open", Some(Tone::Success), 4),
                    ("CI", Some(Tone::Info), 1),
                ],
                7,
            ),
        ];

        for (name, budget, count, expected, expected_width) in cases {
            let plan = plan_plugin_statuses(
                statuses[..*count]
                    .iter()
                    .copied()
                    .map(|(id, text, tone)| (id, text, tone, BadgePresentation::Glyph)),
                *budget,
            );
            let actual: Vec<_> = plan
                .iter()
                .map(|span| (span.text, span.tone, span.width))
                .collect();
            assert_eq!(&actual, expected, "{name}");
            assert_eq!(plan.width, *expected_width, "{name}");
        }
    }

    #[test]
    fn status_plan_shares_lane_between_plugins() {
        let statuses = [
            ("github", "first pull request", None),
            ("github", "second pull request", None),
            ("linear", "ISSUE", None),
        ];
        let plan = plan_plugin_statuses(
            statuses
                .into_iter()
                .map(|(id, text, tone)| (id, text, tone, BadgePresentation::Glyph)),
            32,
        );
        let actual: Vec<_> = plan.iter().map(|span| (span.text, span.width)).collect();
        assert_eq!(
            actual,
            [
                ("first pull request", 18),
                ("ISSUE", 5),
                ("second pull request", 6)
            ]
        );
        assert_eq!(plan.width, 32);
    }

    #[test]
    fn status_plan_keeps_snapshot_order_within_each_round() {
        use BadgePresentation::Glyph;
        let statuses = [
            ("a", "a1", None, Glyph),
            ("b", "b1", None, Glyph),
            ("b", "b2", None, Glyph),
            ("a", "a2", None, Glyph),
        ];
        let plan = plan_plugin_statuses(statuses.into_iter(), 32);
        let actual: Vec<_> = plan.iter().map(|s| s.text).collect();
        assert_eq!(actual, ["a1", "b1", "b2", "a2"]);
    }

    #[test]
    fn status_plan_reserves_space_for_other_plugins() {
        let statuses = [
            ("github", "a very long pull request status label", None),
            ("github", "second", None),
            ("linear", "L", None),
        ];
        let plan = plan_plugin_statuses(
            statuses
                .into_iter()
                .map(|(id, text, tone)| (id, text, tone, BadgePresentation::Glyph)),
            32,
        );
        let actual: Vec<_> = plan.iter().map(|span| (span.text, span.width)).collect();
        assert_eq!(
            actual,
            [("a very long pull request status label", 29), ("L", 1)]
        );
        assert_eq!(plan.width, 32);
    }

    #[test]
    fn status_plan_reserves_mixed_contributor_gaps() {
        use BadgePresentation::{Glyph, Text};
        let statuses = [
            ("a", "a long label", None, Text),
            ("a", "extra", None, Text),
            ("b", "✓", None, Glyph),
            ("c", "issue", None, Text),
        ];
        let plan = plan_plugin_statuses(statuses.into_iter(), 9);
        let actual: Vec<_> = plan
            .iter()
            .map(|s| (s.text, s.separator, s.width))
            .collect();
        assert_eq!(
            actual,
            [("a long label", 2, 2), ("✓", 1, 1), ("issue", 2, 1)]
        );
        assert_eq!(plan.width, 9);
    }

    #[test]
    fn status_plan_ignores_zero_width_contributors() {
        use BadgePresentation::Glyph;
        let statuses = [("a", "\0", None, Glyph), ("b", "✓", None, Glyph)];
        let plan = plan_plugin_statuses(statuses.into_iter(), 2);
        let actual: Vec<_> = plan.iter().map(|s| s.text).collect();
        assert_eq!(actual, ["✓"]);
        assert_eq!(plan.width, 2);
    }

    #[test]
    fn status_plan_admits_later_glyph_in_same_round() {
        use BadgePresentation::{Glyph, Text};
        let statuses = [
            ("a", "✓", None, Glyph),
            ("a", "text", None, Text),
            ("b", "◐", None, Glyph),
            ("b", "✉", None, Glyph),
        ];
        let plan = plan_plugin_statuses(statuses.into_iter(), 6);
        let actual: Vec<_> = plan.iter().map(|s| s.text).collect();
        assert_eq!(actual, ["✓", "◐", "✉"]);
        assert_eq!(plan.width, 6);
    }

    #[test]
    fn status_plan_admits_glyph_after_unaffordable_text() {
        use BadgePresentation::{Glyph, Text};
        let statuses = [
            ("a", "✓", None, Glyph),
            ("b", "Open", None, Text),
            ("b", "✉", None, Glyph),
            ("c", "◐", None, Glyph),
        ];
        let plan = plan_plugin_statuses(statuses.into_iter(), 4);
        let actual: Vec<_> = plan.iter().map(|s| s.text).collect();
        assert_eq!(actual, ["✓", "◐"]);
        assert_eq!(plan.width, 4);
    }

    #[test]
    fn status_plan_skips_unaffordable_contributor_at_span_cap() {
        use BadgePresentation::{Glyph, Text};
        let ids = [
            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o",
        ];
        let statuses = ids.into_iter().map(|id| (id, "✓", None, Glyph)).chain([
            ("rejected", "Open", None, Text),
            ("rejected", "✉", None, Glyph),
            ("last", "◐", None, Glyph),
        ]);
        let plan = plan_plugin_statuses(statuses, 32);
        let actual: Vec<_> = plan.iter().map(|s| s.text).collect();
        assert_eq!(actual, [&["✓"; 15][..], &["◐"]].concat());
        assert_eq!(plan.width, 32);
    }
}
