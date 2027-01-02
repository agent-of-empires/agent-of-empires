//! Input handling for HomeView

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::Position;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::bindings::{self, ActionId};
use super::plugin_pages::{PageIntent, PageKey};
use super::{
    live_send, DragKind, HomeView, MessageIntent, NamespaceIntent, PendingExtensionDecision,
    PendingExtensionOffer, PermissionResponseTarget, PreviewSelection, StopIntent, TerminalMode,
    ViewMode,
};
use crate::plugin::ui_state::TerminalPageState;
use crate::session::config::repo_config;
use crate::session::config::{
    load_config, update_app_state, update_config, GroupByMode, SidebarPosition, SortOrder,
};
use crate::session::{list_profiles_for_display, Instance, Item, LifecycleOperation, Status};
use crate::tui::app::Action;
use crate::tui::dialogs::{
    builtin_commands, CommandPaletteDialog, ConfirmDialog, ContextMenuAction, ContextMenuDialog,
    DeleteDialogConfig, DialogResult, GroupDeleteOptions, GroupDeleteOptionsDialog,
    HooksInstallDialog, InfoDialog, NewSessionData, NewSessionDialog, NoAgentsAction,
    PaletteAction, PaletteCommand, PaletteGroup, Pick, PluginLinkOption, ProfilePickerAction,
    ProjectsDialog, RenameDialog, RenameMode, RepoTrustAction, RestartDialog, SearchPage, Surface,
    TipsDialog, TipsOutcome, UnifiedDeleteDialog, WorktreeNameDialog, JUMP_TO_SESSION,
};
use crate::tui::dialogs::{DashboardLaunch, ServeAction, ServeView};
use crate::tui::diff::{DiffAction, DiffView};
use crate::tui::responsive;
use crate::tui::session_state::SessionState;
use crate::tui::settings::{SettingsAction, SettingsView};
use crate::tui::suggestions::SuggestionsAction;

/// What opening a worker Session in the TUI offers, or why it offers nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum WorkerOpen {
    /// The Session resolves a terminal command; the Daemon's switch plan decides
    /// which actions the dialog offers.
    Switch,
    /// The structured fork it is still preparing has not landed, so the offer waits.
    ForkPending,
    /// The structured fork failed or stopped, still marked pending.
    ForkFailed,
    /// The Session is archived, so it has to be unarchived first.
    Archived,
    /// The Daemon refuses view switches (read-only or City Hall).
    ReadOnly,
    /// The Session is being created or deleted, so it has no view to switch yet.
    InTransition,
    /// The Session's agent has no terminal command; only the Web dashboard draws it.
    WebOnly,
}

/// The actions the Daemon's terminal-switch plan offers, as the confirmation
/// dialog presents them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) struct TerminalSwitchPlan {
    pub title: &'static str,
    pub body: String,
    pub conversation: Option<crate::acp::protocol::TerminalConversation>,
    pub blocked: bool,
}

/// Mirror the dashboard's `terminalSwitchPlan` from a `terminal-check` answer.
pub(in crate::tui) fn terminal_switch_plan(
    check: &crate::acp::protocol::TerminalCheckResponse,
) -> TerminalSwitchPlan {
    use crate::acp::protocol::{
        ContainerState, TerminalContext, TerminalConversation, TerminalSwitchReason,
    };
    const OTHER_CLIENTS: &str = " This changes the Session's runtime for every client, so other devices follow the new runtime.";
    let title = "Switch to terminal";
    match check.context {
        TerminalContext::Continues => {
            let body = if check.reason == Some(TerminalSwitchReason::EarlierConversation) {
                format!(
                    "The terminal returns to this session's earlier conversation, from before structured view.{OTHER_CLIENTS}"
                )
            } else {
                format!(
                    "The conversation continues in the terminal. The structured view is closed.{OTHER_CLIENTS}"
                )
            };
            TerminalSwitchPlan {
                title,
                body,
                conversation: Some(TerminalConversation::Continue),
                blocked: false,
            }
        }
        TerminalContext::StartsFresh => {
            let why = match check.reason {
                Some(TerminalSwitchReason::AgentNotResumable) => {
                    "This agent can't carry a conversation into the terminal."
                }
                Some(TerminalSwitchReason::NoConversationYet) => {
                    "There is no conversation to carry over yet."
                }
                Some(TerminalSwitchReason::ConversationNotBound) => {
                    "This session's conversation isn't linked to the agent's saved history."
                }
                Some(TerminalSwitchReason::Sandboxed) => {
                    "This session runs in a sandbox, which can't carry its conversation into the terminal."
                }
                Some(TerminalSwitchReason::ResumeUnverifiable) => {
                    "This session's earlier conversation can't be verified in the agent's saved history, so it can't be resumed in the terminal."
                }
                _ => "",
            };
            let body = format!(
                "{why} A new conversation starts in the terminal. The structured view is closed.{OTHER_CLIENTS}"
            )
            .trim()
            .to_string();
            TerminalSwitchPlan {
                title,
                body,
                conversation: Some(TerminalConversation::Fresh),
                blocked: false,
            }
        }
        TerminalContext::Blocked => {
            let body = match check.reason {
                Some(TerminalSwitchReason::ConversationNotBound) => {
                    "This session's conversation isn't linked to the agent's saved history, so it can't be carried into the terminal. Bind it with `aoe session set-session-id` first."
                        .to_string()
                }
                Some(TerminalSwitchReason::Sandboxed) => {
                    if check.container == Some(ContainerState::Stopped) {
                        "This session runs in a sandbox that is stopped, so its conversation can't be carried into the terminal yet."
                            .to_string()
                    } else {
                        "This session runs in a sandbox, so its conversation can't be carried into the terminal."
                            .to_string()
                    }
                }
                Some(TerminalSwitchReason::HandoffPending) => {
                    "A view switch is still finishing. Try again in a moment.".to_string()
                }
                Some(TerminalSwitchReason::NoTerminalTool) => format!(
                    "{} has no terminal tool. Switch to another agent before switching to the terminal.",
                    check.agent
                ),
                Some(TerminalSwitchReason::ContextUnconfirmed) => {
                    "The conversation is still being saved. Try again in a moment.".to_string()
                }
                Some(TerminalSwitchReason::CommandSelectorConflict) => {
                    "This session's command picks a conversation with its own session flag, and AoE holds one for it too. Remove the session flag from its command or arguments to switch."
                        .to_string()
                }
                Some(TerminalSwitchReason::SessionChanged) => {
                    "The session changed during the check. Close this dialog and try again."
                        .to_string()
                }
                Some(TerminalSwitchReason::NotStructured) => {
                    "This session isn't in structured view.".to_string()
                }
                _ => "This session can't switch to the terminal right now.".to_string(),
            };
            TerminalSwitchPlan {
                title,
                body,
                conversation: None,
                blocked: true,
            }
        }
        TerminalContext::CommandDecides => {
            let body = format!(
                "This session's own command picks which conversation the terminal opens. The structured view is closed.{OTHER_CLIENTS}"
            );
            TerminalSwitchPlan {
                title,
                body,
                conversation: None,
                blocked: false,
            }
        }
    }
}

/// Fields that decide whether a worker Session resolves a terminal command.
/// A cached answer is kept while these stay equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TerminalResolveKey {
    pub(super) tool: String,
    pub(super) command: String,
    pub(super) agent_name: Option<String>,
    pub(super) terminal_rebind_pending: bool,
    pub(super) profile: String,
    pub(super) repo_path: std::path::PathBuf,
}

/// Whether this build and plugin can open the Web dashboard.
pub(in crate::tui) fn dashboard_available() -> bool {
    cfg!(feature = "web") && !web_plugin_disabled()
}

/// How a preview names the way to answer a choice request: the Web dashboard
/// when this build and plugin can open it, otherwise the standalone option
/// picker via `aoe acp attach <id>`.
pub(in crate::tui) fn choice_answer_hint_for(
    session_id: &str,
    dashboard_available: bool,
) -> String {
    if dashboard_available {
        "Answer in the Web dashboard".to_string()
    } else {
        format!("`aoe acp attach {session_id}` to answer")
    }
}

/// How a preview names the way to answer a pending URL request. The command
/// leads so a narrow pane keeps the full Session ID.
pub(in crate::tui) fn pending_link_hint_for(session_id: &str, dashboard_available: bool) -> String {
    if dashboard_available {
        "link request pending · answer in the Web dashboard".to_string()
    } else {
        format!("`aoe acp attach {session_id}` · link request pending")
    }
}

/// How the Home preview names a pending question. URL requests and
/// single-select forms can be answered in the standalone client; a richer form
/// needs the Web dashboard.
pub(in crate::tui) fn pending_question_hint_for(
    session_id: &str,
    dashboard_available: bool,
    answerable_standalone: bool,
) -> String {
    if dashboard_available {
        if answerable_standalone {
            "The agent has a question. Answer it in the Web dashboard.".to_string()
        } else {
            "The agent has a question. This form needs the Web dashboard.".to_string()
        }
    } else if answerable_standalone {
        format!("`aoe acp attach {session_id}` to answer the agent's question")
    } else {
        "This form needs the Web dashboard. It is unavailable here.".to_string()
    }
}

/// Title and body for a choice request's dialog: the Web dashboard when this
/// build and plugin can open it, otherwise the TUI's standalone option picker
/// via `aoe acp attach <id>`.
pub(in crate::tui) fn choice_request_dialog_for(
    session_id: &str,
    dashboard_available: bool,
) -> (&'static str, String) {
    if dashboard_available {
        (
            "Answer in the Web dashboard",
            "This request offers several answers. Open this Session in the Web dashboard to pick one.".to_string(),
        )
    } else {
        (
            "Answer in the option picker",
            format!(
                "This request offers several answers. Run `aoe acp attach {session_id}` to open the standalone option picker and pick one."
            ),
        )
    }
}

/// The way to a Structured conversation the TUI cannot open: the Web dashboard
/// when this build and plugin can open it, otherwise the CLI attach route.
pub(in crate::tui) fn structured_open_hint_for(
    session_id: &str,
    dashboard_available: bool,
    serve_key: &str,
) -> String {
    if !dashboard_available {
        return format!("Run `aoe acp attach {session_id}` to open it.");
    }
    if serve_key.is_empty() {
        "Open it in the Web dashboard.".to_string()
    } else {
        format!("Press {serve_key} to open the Web dashboard.")
    }
}

/// Empty Trash checkbox keys.
const EMPTY_TRASH_FORCE_FAILED: &str = "force_failed";
const EMPTY_TRASH_DROP_FAILED: &str = "drop_failed";

/// Longest gap between two left-clicks on one row that still counts as a double-click;
/// 400ms matches most desktop environments.
const DOUBLE_CLICK_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(400);

/// The two synthetic bottom-of-sidebar sections. Their headers look like groups in
/// `flat_items` but carry sentinel paths, so the section-scoped context-menu actions
/// resolve which one the cursor is on here instead of repeating the path checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidebarSection {
    Hidden,
    Trash,
    Archived,
}

/// The `aoe.web` plugin serves the dashboard; with it disabled, the Connections row says so
/// and Enter on it explains why.
pub(super) fn web_plugin_disabled() -> bool {
    crate::plugin::registry()
        .get("aoe.web")
        .is_some_and(|p| !p.enabled)
}

impl HomeView {
    /// Tools the new-session dialog and the project form offer.
    pub(super) fn dialog_tools(&self) -> crate::tmux::AvailableTools {
        self.available_tools.clone()
    }
}

/// Whether two list rows name the same session, group, plugin page or Suggested row.
pub(super) fn same_row(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::Session { id: a, .. }, Item::Session { id: b, .. }) => a == b,
        (
            Item::Group {
                path: a,
                profile: a_profile,
                ..
            },
            Item::Group {
                path: b,
                profile: b_profile,
                ..
            },
        ) => a == b && a_profile == b_profile,
        (Item::Suggested { .. }, Item::Suggested { .. }) => true,
        (Item::PluginPage { page: a, .. }, Item::PluginPage { page: b, .. }) => {
            a.plugin_id == b.plugin_id && a.id == b.id
        }
        _ => false,
    }
}

/// Decompose pasted text into `TmuxKey`s safe for the live-send worker.
///
/// A single-line paste travels as one `Literal`, skipping the bracketed-paste wrapping,
/// so a bare shell or an agent that never enabled `\e[?2004h` does not render the markers
/// as text; tabs still go through as `Named("Tab")`.
///
/// A multi-line paste goes to tmux as one `Paste` action, delivered with `load-buffer` +
/// `paste-buffer -p`, so the agent sees one paste rather than N Enter presses (#1546) and
/// tmux brackets it only for panes that set DECSET 2004. `\r\n` pairs coalesce so
/// Windows line endings don't double up, and other control bytes are dropped rather than
/// risk an embedded escape closing the bracketed-paste sequence.
pub(super) fn split_paste_for_live_send(text: &str) -> Vec<live_send::TmuxKey> {
    let has_newline = text.contains('\n') || text.contains('\r');
    if !has_newline {
        return split_inline_paste(text);
    }
    split_bracketed_paste(text)
}

fn split_inline_paste(text: &str) -> Vec<live_send::TmuxKey> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for ch in text.chars() {
        let is_control = (ch as u32) < 0x20 || ch == '\x7f';
        if !is_control {
            buf.push(ch);
            continue;
        }
        if !buf.is_empty() {
            out.push(live_send::TmuxKey::Literal(std::mem::take(&mut buf)));
        }
        if ch == '\t' {
            out.push(live_send::TmuxKey::Named("Tab".to_string()));
        }
        // BEL, ESC, etc.: dropping is friendlier than mapping
        // to a named key that could cancel the agent's input.
    }
    if !buf.is_empty() {
        out.push(live_send::TmuxKey::Literal(buf));
    }
    out
}

fn split_bracketed_paste(text: &str) -> Vec<live_send::TmuxKey> {
    // Hand the payload to tmux as one paste and let `paste-buffer -p` decide about the
    // markers: emitting them ourselves delivered them to every pane, including raw shells
    // and REPLs that never set DECSET 2004, which parse `\e[2` as a partial Insert
    // sequence and self-insert the leftover `00~` / `01~`.
    //
    // tmux replaces LF with CR in the buffer by default, so interior newlines land as
    // before. `\r\n` pairs coalesce here so Windows line endings don't double up, and
    // other control bytes are dropped rather than risk an escape closing the
    // bracketed-paste sequence.
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => out.push('\n'),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' => out.push('\t'),
            c if (c as u32) < 0x20 || c == '\x7f' => {}
            c => out.push(c),
        }
    }

    vec![live_send::TmuxKey::Paste(out)]
}

/// The visible part of the pane that receives input, and how many of its rows are
/// clipped above the preview, so a cell maps to the pane row actually painted there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PaneSlice {
    visible: ratatui::layout::Rect,
    clipped_rows: u16,
}

impl PaneSlice {
    /// The forwarded app's 1-based cell under screen `(col, row)`, clamped into the
    /// visible slice.
    fn cell(self, col: u16, row: u16) -> (u16, u16) {
        let (cx, cy) = map_pane_cell(self.visible, col, row);
        (cx, cy.saturating_add(self.clipped_rows))
    }
}

/// The slice mouse coordinates map into, or `None` when the pointer is not over the
/// pane that receives input.
///
/// Normally the previewed pane is sized to the preview output rect, so the slice is the
/// pane. On a composited preview the rect is the whole window while input still goes to
/// pane 0 alone (#435, #488), so pane 0's slice is the target: mapping against the full
/// rect would report a column past its right edge as though the pane were window-wide.
/// A pointer outside pane 0 is dropped rather than clamped, which would synthesise a
/// click on its border.
pub(super) fn mouse_target(
    cursor: &crate::tmux::PaneCursor,
    view: super::PreviewTextView,
    col: u16,
    row: u16,
) -> Option<PaneSlice> {
    let slice = mouse_pane(cursor, view);
    // Unsplit: containment stays the caller's business (`hit_preview` gates the press)
    // with `map_pane_cell` clamping, so this must not start rejecting cells that used to
    // clamp.
    (cursor.composite_pane0.is_none() || slice.visible.contains(Position::new(col, row)))
        .then_some(slice)
}

/// The input pane's slice within the preview, with no containment test: pane 0 on a
/// composited preview, else the whole preview rect. Pane 0 is placed by
/// [`super::render::live_pane_origin`] from the painted slice, as the cursor is, then
/// clipped to the preview. Split from [`mouse_target`] for mid-gesture events, which are not
/// position-gated so a drag that began on pane 0 completes even after the pointer
/// wanders off it.
fn mouse_pane(cursor: &crate::tmux::PaneCursor, view: super::PreviewTextView) -> PaneSlice {
    let pane = view.pane;
    let Some(rect) = cursor.composite_pane0 else {
        return PaneSlice {
            visible: pane,
            clipped_rows: 0,
        };
    };
    let (x, y) = super::render::live_pane_origin(view, cursor);
    let clip = |start: i32, len: u16, lo: u16, hi: u16| {
        let a = start.clamp(lo as i32, hi as i32);
        let b = (start + len as i32).clamp(lo as i32, hi as i32);
        (a as u16, (b - a) as u16)
    };
    let (vx, width) = clip(x, rect.width, pane.x, pane.right());
    let (vy, height) = clip(y, rect.height, pane.y, pane.bottom());
    PaneSlice {
        visible: ratatui::layout::Rect {
            x: vx,
            y: vy,
            width,
            height,
        },
        clipped_rows: (vy as i32 - y).clamp(0, u16::MAX as i32) as u16,
    }
}

/// Map a hovered screen cell into a forwarded app's 1-based mouse coordinate space,
/// relative to `pane` and clamped inside it; an unpopulated rect falls back to the
/// top-left cell. Shared by the wheel- and click-forward byte builders.
fn map_pane_cell(pane: ratatui::layout::Rect, col: u16, row: u16) -> (u16, u16) {
    if pane.width == 0 || pane.height == 0 {
        (1u16, 1u16)
    } else {
        let cx = col.saturating_sub(pane.x).min(pane.width - 1) + 1;
        let cy = row.saturating_sub(pane.y).min(pane.height - 1) + 1;
        (cx, cy)
    }
}

/// Build the mouse-wheel bytes to forward to a full-screen app under the live preview.
/// `up` selects wheel-up (button 64) over wheel-down (65); `sgr` selects the SGR (1006)
/// encoding over legacy X10, matching whatever the app enabled.
fn wheel_mouse_bytes(up: bool, sgr: bool, (cx, cy): (u16, u16)) -> Vec<u8> {
    let button: u16 = if up { 64 } else { 65 };
    if sgr {
        // SGR (1006): textual, press marker `M`. No coordinate limit.
        format!("\x1b[<{button};{cx};{cy}M").into_bytes()
    } else {
        // Legacy X10: `ESC [ M` then three bytes, each value + 32. Bytes top out at 255,
        // so clamp coordinates at 223; preview cells are far below that.
        let enc = |v: u16| (v.min(223) + 32) as u8;
        vec![0x1b, b'[', b'M', enc(button), enc(cx), enc(cy)]
    }
}

/// Build the bytes for one forwarded mouse button event at the app's 1-based cell.
/// `base_button` is the SGR low-bits code (left=0, middle=1, right=2), `release` a
/// button-up, `motion` a drag. Mirrors `wheel_mouse_bytes`, which covers the wheel buttons.
fn mouse_event_bytes(
    base_button: u16,
    release: bool,
    motion: bool,
    sgr: bool,
    (cx, cy): (u16, u16),
) -> Vec<u8> {
    // The motion bit (32) rides on press/drag reports in both encodings.
    let cb = base_button + if motion { 32 } else { 0 };
    if sgr {
        // SGR (1006): press/drag end with `M`, release with `m`; the button
        // identity survives on release (unlike X10).
        let end = if release { 'm' } else { 'M' };
        format!("\x1b[<{cb};{cx};{cy}{end}").into_bytes()
    } else {
        // Legacy X10: `ESC [ M` then three bytes, each value + 32 (clamped at
        // 223). A release can't carry a button, so it uses the agnostic 3.
        let enc = |v: u16| (v.min(223) + 32) as u8;
        let btn = if release { 3 } else { cb };
        vec![0x1b, b'[', b'M', enc(btn), enc(cx), enc(cy)]
    }
}

/// The bare mouse-motion (hover) bytes to forward to the previewed pane, or `None` when
/// the app didn't ask for them: only an app in any-event tracking (DEC 1003) gets bare
/// motion, since a 1000/1002 app never expects a no-button report. The report is the
/// button-agnostic code 3 plus the motion bit, what a real terminal emits, so an app that
/// highlights content under the pointer reacts as it would over a direct attach.
fn hover_forward_bytes(
    cursor: &crate::tmux::PaneCursor,
    view: super::PreviewTextView,
    col: u16,
    row: u16,
) -> Option<Vec<u8>> {
    let target = mouse_target(cursor, view, col, row)?;
    (cursor.alternate_on && cursor.mouse_all)
        .then(|| mouse_event_bytes(3, false, true, cursor.mouse_sgr, target.cell(col, row)))
}

/// Page presses per wheel notch for a no-mouse full-screen app: such apps scroll on
/// `PageUp`/`PageDown` with no finer keyboard step, and a page per notch reads as a
/// normal flick to scroll.
const WHEEL_PAGE_STEP: usize = 1;

/// What to forward to the previewed full-screen pane for one wheel notch, or `None` to
/// fall back to the capture-window scroll. Pure, so the branch (page keys vs raw mouse
/// bytes vs no forward) is asserted without a worker; see `forward_wheel_to_preview`.
fn wheel_forward_key(
    cursor: &crate::tmux::PaneCursor,
    up: bool,
    view: super::PreviewTextView,
    col: u16,
    row: u16,
) -> Option<live_send::TmuxKey> {
    if !cursor.alternate_on {
        return None;
    }
    // Outside pane 0 on a composited preview there is nothing to drive, and paging pane 0
    // because the wheel turned elsewhere would be a scroll the user did not aim.
    let target = mouse_target(cursor, view, col, row)?;
    if cursor.mouse_tracking {
        Some(live_send::TmuxKey::HexBytes(wheel_mouse_bytes(
            up,
            cursor.mouse_sgr,
            target.cell(col, row),
        )))
    } else {
        // No mouse tracking: send `PageUp`/`PageDown`, not arrows, which a full-screen
        // app reads as cursor or history navigation. The page keys scroll its transcript
        // regardless of cursor-key mode.
        Some(live_send::TmuxKey::NamedRepeat {
            name: if up { "PageUp" } else { "PageDown" }.to_string(),
            count: WHEEL_PAGE_STEP,
        })
    }
}

pub(super) fn parse_hotkey(s: &str) -> Option<(KeyCode, KeyModifiers)> {
    let (modifier, key) = s.split_once('+')?;
    if !modifier.eq_ignore_ascii_case("alt") {
        return None;
    }
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some((KeyCode::Char(ch.to_ascii_lowercase()), KeyModifiers::ALT))
}

/// Validate tool hotkey strings, returning human-readable warnings for any that fail to
/// parse. Tool hotkeys must match `Alt+<single-char>`, so a typo surfaces as an error
/// rather than a silently dead binding.
pub(super) fn validate_tool_hotkeys(
    tools: &std::collections::HashMap<String, crate::session::config::ToolSessionConfig>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (name, config) in tools {
        if let Some(ref hotkey) = config.hotkey {
            if parse_hotkey(hotkey).is_none() {
                let msg = format!(
                    "Tool '{}': invalid hotkey '{}' (expected format: Alt+<letter>)",
                    name, hotkey
                );
                tracing::warn!("{}", msg);
                warnings.push(msg);
            }
        }
    }
    warnings
}

/// Sorted lookup of `(tool_name, KeyCode, KeyModifiers)` for every tool whose `hotkey`
/// parses, sorted by name so the alphabetically first tool wins a duplicate. Built at
/// startup and on settings reload, then iterated on every keystroke.
pub(super) fn build_tool_hotkey_cache(
    tools: &std::collections::HashMap<String, crate::session::config::ToolSessionConfig>,
) -> Vec<(String, KeyCode, KeyModifiers)> {
    let mut sorted: Vec<_> = tools.iter().collect();
    sorted.sort_by_key(|(name, _)| name.to_owned());
    sorted
        .into_iter()
        .filter_map(|(name, config)| {
            let hotkey_str = config.hotkey.as_deref()?;
            let (code, modifiers) = parse_hotkey(hotkey_str)?;
            Some((name.clone(), code, modifiers))
        })
        .collect()
}

/// Pull the cell symbols in columns `[from, to_excl)` out of a parsed scrollback `Line`.
/// The line is laid back out into a one-row buffer at the pane width, so wide characters,
/// combining marks and right-edge truncation resolve exactly as ratatui rendered them.
/// Unwritten cells read as a space, which the caller trims.
fn slice_line_columns(line: &ratatui::text::Line, from: u16, to_excl: u16, width: u16) -> String {
    crate::tui::components::text::line_columns(line, width).slice(from, to_excl.min(width))
}

const PAGE_STEP: u16 = 10;

pub(super) fn reply_error_dialog(error: &anyhow::Error) -> InfoDialog {
    let title = if error.is::<crate::plugin::agent_integration::ReplyNotWoken>() {
        "Agent Not Woken"
    } else {
        "Response Not Sent"
    };
    InfoDialog::new(title, &error.to_string())
}

impl HomeView {
    pub(in crate::tui) fn selected_is_trashed(&self) -> bool {
        self.selected_session
            .as_deref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|inst| inst.is_trashed())
    }

    pub(in crate::tui) fn retained_reader_focused(&self) -> bool {
        self.selected_session
            .as_deref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|inst| {
                inst.is_trashed()
                    && self
                        .retained_focus
                        .as_ref()
                        .is_some_and(|(id, generation)| {
                            id == &inst.id && *generation == inst.lifecycle_generation
                        })
            })
    }

    fn selected_dialog_target(&self) -> Option<super::SessionDialogTarget> {
        let instance = self.get_instance(self.selected_session.as_deref()?)?;
        Some(super::SessionDialogTarget {
            session_id: instance.id.clone(),
            source_profile: instance.source_profile.clone(),
            lifecycle_generation: instance.lifecycle_generation,
        })
    }

    fn reconcile_session_dialog(&mut self) {
        let Some(target) = self.session_dialog_target.as_ref() else {
            return;
        };
        let session_rename = self
            .rename_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.mode() == RenameMode::Session);
        if !session_rename
            && self.worktree_name_dialog.is_none()
            && self.restart_dialog.is_none()
            && self.tool_picker_dialog.is_none()
            && self.permission_response_dialog.is_none()
        {
            self.session_dialog_target = None;
            return;
        }
        let valid = self.selected_session.as_deref() == Some(target.session_id.as_str())
            && self
                .get_instance(&target.session_id)
                .is_some_and(|instance| {
                    instance.source_profile == target.source_profile
                        && instance.lifecycle_generation == target.lifecycle_generation
                        && !instance.is_trashed()
                        && (self.permission_response_dialog.is_none() || !instance.is_archived())
                });
        if valid {
            return;
        }
        if session_rename {
            self.rename_dialog = None;
        }
        self.worktree_name_dialog = None;
        self.restart_dialog = None;
        self.tool_picker_dialog = None;
        self.permission_response_dialog = None;
        self.pending_permission_response = None;
        self.session_dialog_target = None;
        self.info_dialog = Some(InfoDialog::new(
            "Session Changed",
            "The session changed or is no longer selected. The pending edit or response was cancelled.",
        ));
    }

    fn new_session_delete_dialog(
        &self,
        instance: &Instance,
        config: DeleteDialogConfig,
    ) -> anyhow::Result<super::SessionDeleteDialog> {
        let row = self
            .session_feed
            .applied_session(&instance.id)
            .ok_or_else(|| anyhow::anyhow!("Current session identity is not available"))?;
        anyhow::ensure!(
            row.profile == instance.source_profile
                && row.lifecycle_generation == instance.lifecycle_generation,
            "Session changed; reopen the delete confirmation"
        );
        let trashed_at = row
            .trashed_at
            .as_deref()
            .map(crate::time::Timestamp::parse_rfc3339)
            .transpose()?;
        anyhow::ensure!(
            trashed_at == instance.trashed_at,
            "Trash identity changed; reopen the delete confirmation"
        );
        let mut request = crate::daemon::DeleteSessionBody::default();
        if let Some(stamp) = trashed_at {
            let identity = row
                .trash_lifecycle_id
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Canonical trash identity is not available"))?;
            anyhow::ensure!(
                instance.trash_lifecycle_id.as_ref() == Some(identity),
                "Trash identity changed; reopen the delete confirmation"
            );
            request.expected_trash = true;
            request.expected_trashed_at = Some(stamp);
            request.expected_generation = Some(row.lifecycle_generation);
            request.expected_trash_lifecycle_id = Some(identity.clone());
        }
        Ok(super::SessionDeleteDialog {
            dialog: UnifiedDeleteDialog::new(
                instance.title.clone(),
                config,
                &instance.source_profile,
            ),
            target: super::SessionDialogTarget {
                session_id: instance.id.clone(),
                source_profile: instance.source_profile.clone(),
                lifecycle_generation: instance.lifecycle_generation,
            },
            request,
        })
    }

    fn delete_confirmation_is_current(&self, pending: &super::SessionDeleteDialog) -> bool {
        let target = &pending.target;
        if self.selected_session.as_deref() != Some(target.session_id.as_str()) {
            return false;
        }
        let Some(instance) = self.get_instance(&target.session_id) else {
            return false;
        };
        let Some(row) = self.session_feed.applied_session(&target.session_id) else {
            return false;
        };
        if instance.source_profile != target.source_profile
            || row.profile != target.source_profile
            || instance.lifecycle_generation != target.lifecycle_generation
            || row.lifecycle_generation != target.lifecycle_generation
            || matches!(instance.status, Status::Creating | Status::Deleting)
            || instance.is_trashed() != pending.request.expected_trash
            || row.trashed_at.is_some() != pending.request.expected_trash
        {
            return false;
        }
        !pending.request.expected_trash
            || (instance.trashed_at == pending.request.expected_trashed_at
                && instance.trash_lifecycle_id == pending.request.expected_trash_lifecycle_id
                && row.trash_lifecycle_id == pending.request.expected_trash_lifecycle_id
                && row
                    .trashed_at
                    .as_deref()
                    .and_then(|stamp| crate::time::Timestamp::parse_rfc3339(stamp).ok())
                    == pending.request.expected_trashed_at)
    }

    pub(super) fn reconcile_delete_confirmation(&mut self) -> bool {
        if self
            .unified_delete_dialog
            .as_ref()
            .is_none_or(|pending| self.delete_confirmation_is_current(pending))
        {
            return false;
        }
        self.unified_delete_dialog = None;
        self.info_dialog = Some(InfoDialog::new(
            "Session Changed",
            "The session changed or is no longer selected. The pending deletion was cancelled.",
        ));
        true
    }

    fn trash_confirmation_is_current(&self, target: &super::TrashDialogTarget) -> bool {
        self.session_feed.applied_epoch() == Some(target.epoch.as_str())
            && self
                .get_instance(&target.session_id)
                .is_some_and(|instance| {
                    instance.source_profile == target.source_profile
                        && instance.lifecycle_generation == target.lifecycle_generation
                        && !instance.is_trashed()
                })
            && self
                .session_feed
                .applied_session(&target.session_id)
                .is_some_and(|row| {
                    row.profile == target.source_profile
                        && row.lifecycle_generation == target.lifecycle_generation
                        && row.trashed_at.is_none()
                })
    }

    fn reconcile_trash_confirmation(&mut self) {
        if self
            .pending_trash_session
            .as_ref()
            .is_none_or(|target| self.trash_confirmation_is_current(target))
        {
            return;
        }
        self.pending_trash_session = None;
        if self
            .confirm_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.action() == "trash_session")
        {
            self.confirm_dialog = None;
            self.info_dialog = Some(InfoDialog::new(
                "Session Changed",
                "The session changed. The pending trash operation was cancelled.",
            ));
        }
    }

    pub(in crate::tui) fn enforce_trash_read_only(&mut self) {
        self.reconcile_trash_confirmation();
        self.reconcile_session_dialog();
        self.reconcile_delete_confirmation();
        if !self.selected_is_trashed() {
            return;
        }
        self.exit_live_send_if_active();
        self.drop_native_attachment(super::send::Dropped::Refused(super::send::TRASH_READ_ONLY));
        if self.preview_capture_target.is_some() {
            self.sync_preview_capture_worker(None);
        }
        self.mouse_forward_btn = None;
        self.hover_forward_cell = None;
        self.send_message_dialog = None;
        self.pending_message = None;
        self.permission_response_dialog = None;
        self.pending_permission_response = None;
        self.restart_dialog = None;
        self.tool_picker_dialog = None;
        self.plugin_link_picker_dialog = None;
        if self
            .rename_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.mode() == RenameMode::Session)
        {
            self.rename_dialog = None;
        }
        self.worktree_name_dialog = None;
        self.attach_project_dialog = None;
        self.snooze_duration_dialog = None;
        self.pending_snooze_session = None;
        self.diff_view = None;
        self.pending_stop_session = None;
        self.pending_stop_auxiliary = None;
        if self
            .confirm_dialog
            .as_ref()
            .is_some_and(|dialog| matches!(dialog.action(), "stop_auxiliary" | "stop_session"))
        {
            self.confirm_dialog = None;
        }
        if self
            .context_menu
            .as_ref()
            .is_some_and(|menu| !menu.is_read_only_session_menu())
        {
            self.context_menu = None;
        }
    }

    pub fn is_diff_open(&self) -> bool {
        self.diff_view.is_some()
    }

    /// Whether the full-screen Settings takeover is showing. The wheel scroll gate in
    /// `app.rs` uses this so the whole screen counts as a scroll target, since the
    /// list/preview hit rects it replaced are stale.
    /// Full-screen surfaces that own the wheel wherever the pointer is, over
    /// list and preview rects that are stale beneath them.
    pub fn owns_wheel(&self) -> bool {
        self.settings_view.is_some() || self.show_help
    }

    pub fn hit_preview(&self, col: u16, row: u16) -> bool {
        self.preview_area.contains(Position::from((col, row)))
    }

    /// The diff pane, or the whole screen while a diff modal is open.
    pub fn hit_diff(&self, col: u16, row: u16) -> bool {
        self.diff_view.as_ref().is_some_and(DiffView::has_modal)
            || self.diff_area.contains(Position::from((col, row)))
    }

    /// Forward a hover event to the diff view's file-list panel.
    /// Returns true when the focused file changed.
    pub fn handle_diff_hover(&mut self, col: u16, row: u16) -> bool {
        if let Some(view) = &mut self.diff_view {
            view.handle_hover(col, row)
        } else {
            false
        }
    }

    pub(super) fn has_tool_targets(&self) -> bool {
        !self.tool_configs.is_empty()
            || self
                .selected_session
                .as_ref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|row| {
                    row.auxiliary.iter().any(|observation| {
                        matches!(
                            observation.target,
                            crate::session::AuxiliaryTarget::Tool { .. }
                        )
                    })
                })
    }

    fn open_tool_picker(&mut self) {
        self.session_dialog_target = self.selected_dialog_target();
        let observed = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .into_iter()
            .flat_map(|row| row.auxiliary.iter())
            .filter_map(|observation| match &observation.target {
                crate::session::AuxiliaryTarget::Tool { tool_name } => Some(tool_name.as_str()),
                _ => None,
            });
        self.tool_picker_dialog = Some(crate::tui::dialogs::ToolPickerDialog::new(
            &self.tool_configs,
            observed,
        ));
    }

    fn activate_tool(&mut self, tool_name: String, toggle_current: bool) -> Option<Action> {
        if self.selected_is_trashed() {
            return None;
        }
        let observed = self.selected_session.as_ref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|row| row.auxiliary.iter().any(|observation| {
                matches!(&observation.target, crate::session::AuxiliaryTarget::Tool { tool_name: name } if name == &tool_name)
            }));
        let recovery_only = observed
            && self
                .tool_configs
                .get(&tool_name)
                .is_none_or(|config| config.background || config.command.trim().is_empty());
        if recovery_only {
            self.cancel_native_attachment();
            self.exit_live_send_if_active();
            self.view_mode = if toggle_current
                && matches!(&self.view_mode, ViewMode::Tool(current) if current == &tool_name)
            {
                ViewMode::Structured
            } else {
                ViewMode::Tool(tool_name)
            };
            self.preview_scroll_offset = 0;
            self.tool_preview_cache = super::PreviewCache::default();
            return None;
        }
        if !self.tool_configs.contains_key(&tool_name) {
            return None;
        }
        let (background, command_is_empty) = self
            .tool_configs
            .get(&tool_name)
            .map(|config| (config.background, config.command.trim().is_empty()))
            .expect("configured tool");

        if !background {
            if toggle_current
                && matches!(&self.view_mode, ViewMode::Tool(current) if current == &tool_name)
            {
                // The pending native preparation was bound to the mode being
                // left, so its lease must not outlive it.
                self.cancel_native_attachment();
                self.view_mode = ViewMode::Structured;
                return None;
            } else {
                self.view_mode = ViewMode::Tool(tool_name.clone());
                self.preview_scroll_offset = 0;
                self.tool_preview_cache = super::PreviewCache::default();
            }
            if let Some(id) = self.selected_session.clone() {
                if let Err(error) = self.prepare_native_attachment(
                    &id,
                    super::panes::NativePane::Auxiliary(crate::session::AuxiliaryTarget::Tool {
                        tool_name,
                    }),
                    crate::terminal::get_size(),
                    super::panes::PaneIntent::Preview,
                ) {
                    self.info_dialog =
                        Some(InfoDialog::new("Tool preview failed", &error.to_string()));
                }
            }
            return None;
        }

        if command_is_empty {
            self.info_dialog = Some(InfoDialog::new(
                "Tool command missing",
                &format!("Tool '{}' has no command configured", tool_name),
            ));
            return None;
        }

        let Some(session_id) = self.selected_session.clone() else {
            self.info_dialog = Some(InfoDialog::new(
                "No session selected",
                "Select a session before running a background tool.",
            ));
            return None;
        };

        if let Some(inst) = self.get_instance(&session_id) {
            if matches!(inst.status, Status::Creating | Status::Deleting) {
                self.info_dialog = Some(InfoDialog::new(
                    "Session not ready",
                    "This session is still being created or deleted.",
                ));
                return None;
            }
        }

        Some(Action::RunBackgroundToolSession(session_id, tool_name))
    }

    /// Whether the key matches a configured tool session hotkey. On duplicates the
    /// alphabetically first tool name wins, since the cache is sorted by name.
    fn match_tool_hotkey(&self, key: &KeyEvent) -> Option<String> {
        for (name, code, modifiers) in &self.tool_hotkey_cache {
            if key.code == *code && key.modifiers == *modifiers {
                return Some(name.clone());
            }
        }
        None
    }

    pub fn hit_list(&self, col: u16, row: u16) -> bool {
        self.list_area.contains(Position::from((col, row)))
    }

    /// The `KeyEvent` a footer-toolbar button at `(col, row)` synthesizes, or `None` when
    /// the click misses every button; the caller routes it through the normal key handler
    /// so a click behaves like the shortcut. `None` while a non-live overlay is open: the
    /// footer is drawn underneath it, but the overlay owns clicks.
    pub fn footer_button_at(&self, col: u16, row: u16) -> Option<KeyEvent> {
        if self.has_non_live_send_overlay() {
            return None;
        }
        crate::tui::dialogs::hit(&self.footer_buttons, col, row)
    }

    /// Handle a left-click on the sidebar collapse/expand affordances: the button on the
    /// expanded list's top-right border, or anywhere in the collapsed strip. True when the
    /// click toggled one, so the caller stops before the row-click path. The button sits
    /// inside `list_area`, so this MUST run before `hit_list`. No-op while a non-live overlay
    /// is open, so the sidebar can't toggle behind a modal.
    pub fn handle_sidebar_collapse_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() {
            return false;
        }
        let pos = Position::from((col, row));
        if self.collapse_button_area.contains(pos) || self.expand_strip_area.contains(pos) {
            self.toggle_sidebar_collapsed();
            true
        } else {
            false
        }
    }

    /// Open the read-only System Health view when the compact strip is clicked.
    pub fn handle_diagnostics_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() {
            return false;
        }
        if self.diagnostics_area.contains(Position::from((col, row))) {
            self.open_system_health();
            true
        } else {
            false
        }
    }

    /// Click on the footer tips badge: open the tips overlay, returning true when the
    /// click was on it. Gated on no overlay being open, since the badge rect is captured
    /// behind a modal and a corner click must not punch through.
    pub fn handle_tips_badge_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() || self.diff_view.is_some() {
            return false;
        }
        let hit = self
            .tips_badge_rect
            .is_some_and(|r| r.contains(Position::from((col, row))));
        if hit {
            self.open_tips_dialog();
        }
        hit
    }

    /// The running web dashboard's URL, for the header link and the palette. None during a
    /// runtime takeover, where the Serve key does nothing either.
    pub(super) fn web_dashboard_link(&self) -> Option<&str> {
        let connected = self.sidebar_source == crate::tui::session_feed::SidebarSource::Daemon;
        if !self.serve_running || !connected || web_plugin_disabled() {
            return None;
        }
        self.serve_url.as_deref()
    }

    /// Open the web dashboard in the browser. The flash never names the URL, which can
    /// carry the token.
    pub(super) fn open_web_dashboard(&mut self) {
        if let Some(url) = self.web_dashboard_link().map(str::to_owned) {
            self.open_dashboard_url(&url, "the web dashboard");
        }
    }

    /// `what` names it in the flash, which must not show the URL.
    pub(super) fn open_dashboard_url(&mut self, url: &str, what: &str) {
        let status = match crate::util::open_url::open_url(url) {
            Ok(()) => format!("opened {what}"),
            Err(e) => {
                crate::tui::clipboard::copy_to_clipboard(url);
                format!("{e}; copied the link to {what}")
            }
        };
        self.flash_status(status);
    }

    /// Whether the sidebar header's web link takes clicks and shows hover; gated like the
    /// tips badge.
    pub(super) fn web_link_clickable(&self) -> bool {
        !self.has_non_live_send_overlay() && self.diff_view.is_none()
    }

    /// Click on the sidebar header's web link.
    pub fn handle_web_link_click(&mut self, col: u16, row: u16) -> bool {
        if !self.web_link_clickable() {
            return false;
        }
        let hit = self
            .web_link_rect
            .is_some_and(|r| r.contains(Position::from((col, row))));
        if hit {
            self.open_web_dashboard();
        }
        hit
    }

    /// Whether a bare `c` runs something on Home in some state, so a one-line prompt can't
    /// offer it.
    pub(super) fn home_takes_char(&self, c: char) -> bool {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        self.match_tool_hotkey(&key).is_some()
            || bindings::binds_chord_in_any_context(&key, self.strict_hotkeys)
            || bindings::resolve(&key, self.strict_hotkeys, &self.bindings_ctx(false)).is_some()
            || self.plugin_command_for_key(&key).is_some()
    }

    /// Click on one of the question line's answers, the same as its key.
    pub fn handle_home_ask_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() {
            return false;
        }
        let Some(yes) = crate::tui::dialogs::hit(&self.home_ask_targets, col, row) else {
            return false;
        };
        self.answer_home_ask(yes);
        true
    }

    pub fn handle_setting_notice_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() {
            return false;
        }
        let Some(dismiss) = self.setting_notice_dismiss else {
            return false;
        };
        if !crate::tui::dialogs::contains(dismiss, col, row) {
            return false;
        }
        self.dismiss_setting_notice();
        true
    }

    /// Cancel gestures tied to old screen coordinates before moving the sidebar.
    pub(super) fn set_sidebar_position(&mut self, position: SidebarPosition) {
        if self.sidebar_position == position {
            return;
        }
        match self.drag_state {
            Some(DragKind::ListDivider | DragKind::StackedListDivider) => {
                self.handle_drag_end();
            }
            Some(DragKind::PreviewSelect) => {
                self.clear_preview_selection();
            }
            _ => {}
        }
        self.sidebar_position = position;
    }

    /// Hit the shared list/preview border. Overlays block resizing.
    pub fn hit_divider(&self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay() {
            return false;
        }
        if let Some(div_row) = self.divider_row {
            return row == div_row && col >= self.list_area.x && col < self.list_area.right();
        }
        let Some(div_col) = self.divider_col else {
            return false;
        };
        if col != div_col {
            return false;
        }
        let list_y = self.list_area.y;
        let list_bottom = self.list_area.bottom();
        row >= list_y && row < list_bottom
    }

    fn seed_preview_scroll_from_view(&mut self) {
        if matches!(self.view_mode, ViewMode::Terminal)
            && self.live_send.is_none()
            && self.preview_scroll_offset == 0
            && !self.preview_explicit_tail
            && self.preview_selection.is_none()
        {
            let view = self.preview_text_view;
            self.preview_scroll_offset = view
                .total_lines
                .saturating_sub(view.pane.height as usize)
                .saturating_sub(view.first_line)
                .min(u16::MAX as usize) as u16;
        }
    }

    /// Begin a drag if `(col, row)` is on the divider or inside the preview pane, in or
    /// out of live mode. True when a drag started, so the caller marks the event handled
    /// and skips the row-click path.
    ///
    /// Divider drags resize the list/preview split. Preview-pane drags start an in-app
    /// text selection: terminal-native drag-select cannot reach the preview because mouse
    /// events are captured for wheel scroll, and one mechanism has to work on Mosh and
    /// mobile clients where Shift-bypass does nothing.
    pub fn handle_drag_start(&mut self, col: u16, row: u16) -> bool {
        if self.hit_divider(col, row) {
            self.drag_state = Some(if self.divider_row.is_some() {
                DragKind::StackedListDivider
            } else {
                DragKind::ListDivider
            });
            return true;
        }
        // Modals that aren't live-send sit over the preview, so a click inside
        // `preview_area` while one is open belongs to the modal and must not seed a hidden
        // selection. `handle_drag_move`'s cancel branch covers a modal opening mid-drag.
        if self.has_non_live_send_overlay() {
            return false;
        }
        // Seed the selection in content coords so it survives a scroll and can span more
        // than one page. `contains` also requires a painted content row, so a drag over an
        // empty pane is a no-op rather than a phantom selection.
        let view = self.preview_text_view;
        if view.contains(col, row) {
            let previous_offset = self.preview_scroll_offset;
            self.seed_preview_scroll_from_view();
            self.preview_click_seed = (previous_offset != self.preview_scroll_offset)
                .then_some(self.preview_scroll_offset);
            let cell = view.screen_to_content(col, row);
            self.preview_selection = Some(PreviewSelection {
                anchor: cell,
                extent: cell,
                finalized: false,
            });
            self.drag_state = Some(DragKind::PreviewSelect);
            return true;
        }
        false
    }

    /// Resize the list while reserving preview space, or update a text selection.
    ///
    /// True when state changed, so the caller redraws. Nothing persists per tick: the
    /// divider saves on release and the preview-select path emits OSC 52 on release.
    pub fn handle_drag_move(&mut self, col: u16, row: u16) -> bool {
        // The settings scrollbar belongs to the overlay itself.
        if matches!(self.drag_state, Some(DragKind::SettingsScrollbar)) {
            if let Some(view) = &mut self.settings_view {
                return view.scrollbar_drag_to_row(row);
            }
            // Settings closed mid-drag (shouldn't happen while the button
            // is held); drop the stale drag so the next Up is a no-op.
            self.drag_state = None;
            return false;
        }
        // Live mode keeps the separator interactive; real overlays end the gesture.
        let drag_is_preview = matches!(self.drag_state, Some(DragKind::PreviewSelect));
        if self.has_non_live_send_overlay() && self.drag_state.is_some() {
            if drag_is_preview {
                self.drag_state = None;
                self.preview_selection = None;
                self.preview_copy_pending = false;
                self.preview_copy_text = None;
            } else {
                self.handle_drag_end();
            }
            return false;
        }
        match self.drag_state {
            Some(DragKind::ListDivider) => {
                if self.divider_col.is_none() {
                    self.handle_drag_end();
                    return false;
                }
                let proposed = match self.sidebar_position {
                    SidebarPosition::Left => col as i32 - self.list_area.x as i32,
                    SidebarPosition::Right => self.list_area.right() as i32 - 1 - col as i32,
                };

                // Match the keyboard shrink limit and reserve preview space.
                let ceiling = self
                    .main_area_width
                    .saturating_sub(responsive::PREVIEW_MIN_WIDTH);
                let max_width = ceiling.max(10);
                let clamped = proposed.clamp(10, max_width as i32) as u16;

                if clamped == self.list_width {
                    return false;
                }
                self.list_width = clamped;
                true
            }
            Some(DragKind::StackedListDivider) => {
                if self.divider_row.is_none() {
                    self.handle_drag_end();
                    return false;
                }
                let proposed = row.saturating_sub(self.list_area.y);
                let height = responsive::stacked_list_height(self.main_area_height, Some(proposed));
                if responsive::stacked_list_height(self.main_area_height, self.list_height)
                    == height
                {
                    return false;
                }
                self.list_height = Some(height);
                true
            }
            Some(DragKind::PreviewSelect) => {
                let view = self.preview_text_view;
                let pane = view.pane;
                if view.total_lines == 0 || pane.width == 0 || pane.height == 0 {
                    return false;
                }
                // Record the live pointer cell so `tick_preview_autoscroll` can keep
                // extending while the cursor is held at the edge. The scroll is not done
                // here: crossterm emits Drag events only on movement, so scrolling
                // per-event makes a held cursor stall and a moving one lurch.
                self.preview_drag_pos = Some((col, row));
                let new_extent = view.screen_to_content(col, row);
                let Some(sel) = self.preview_selection.as_mut() else {
                    return false;
                };
                if sel.extent == new_extent {
                    return false;
                }
                sel.extent = new_extent;
                true
            }
            // Handled by the early return at the top of this function.
            Some(DragKind::SettingsScrollbar) => false,
            None => false,
        }
    }

    /// Advance an edge-held preview drag by one line, driven by the event loop's ~33ms
    /// ticker rather than by mouse events, so holding the cursor at an edge scrolls
    /// continuously and grows the selection past a page. Returns whether anything moved.
    pub fn tick_preview_autoscroll(&mut self) -> bool {
        if !matches!(self.drag_state, Some(DragKind::PreviewSelect)) {
            return false;
        }
        let Some((col, row)) = self.preview_drag_pos else {
            return false;
        };
        let view = self.preview_text_view;
        let pane = view.pane;
        if view.total_lines == 0 || pane.width == 0 || pane.height == 0 {
            return false;
        }
        let at_top = row <= pane.y;
        let at_bottom = row >= pane.bottom().saturating_sub(1);
        if !at_top && !at_bottom {
            // Cursor pulled back inside the pane: arm the next edge entry
            // to scroll immediately rather than wait out the interval.
            self.preview_autoscroll_at = None;
            return false;
        }
        // Pace the scroll to a steady cadence regardless of how often the loop woke, so
        // the speed is even instead of racing capture-worker activity. Line scroll and the
        // wheel forward are fine-grained, so they run fast and read as smooth; the
        // no-mouse page-key fallback stays slow, since each press scrolls a whole page.
        const AUTOSCROLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);
        const PAGE_FORWARD_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        let forward_interval = if self.preview_forwards_mouse().is_some() {
            AUTOSCROLL_INTERVAL
        } else {
            PAGE_FORWARD_INTERVAL
        };
        let line_ready = self
            .preview_autoscroll_at
            .is_none_or(|prev| now.duration_since(prev) >= AUTOSCROLL_INTERVAL);
        let forward_ready = self
            .preview_autoscroll_at
            .is_none_or(|prev| now.duration_since(prev) >= forward_interval);
        // First try the aoe-side capture-window scroll (normal-buffer panes
        // with real scrollback).
        if line_ready {
            let scrolled = if at_top {
                self.scroll_preview_offset(1)
            } else {
                self.scroll_preview_offset(-1)
            };
            if scrolled {
                self.preview_click_seed = None;
                self.preview_autoscroll_at = Some(now);
                let col_off = col.clamp(pane.x, pane.right().saturating_sub(1)) - pane.x;
                // Pin the extent to the revealed edge line in `from_bottom` terms, which
                // the new offset gives directly: the bottom visible line sits `offset`
                // lines up from the newest, the top `offset + height - 1`. Deriving it
                // from the offset rather than the stale `total_lines` keeps it correct
                // before the next capture.
                let offset = if self.selected_is_trashed() {
                    self.retained_scroll_offset
                } else {
                    self.preview_scroll_offset as usize
                };
                let from_bottom = if at_top {
                    offset + (pane.height as usize).saturating_sub(1)
                } else {
                    offset
                };
                if let Some(sel) = self.preview_selection.as_mut() {
                    sel.extent = (col_off, from_bottom);
                }
                return true;
            }
        }
        // The capture-window scroll is inert for a full-screen agent, which has no
        // aoe-side scrollback, so forward what a wheel notch would send and scroll its own
        // transcript instead (#2421). The extent stays pinned to the screen edge; the
        // agent's redraw reveals more text under the held selection.
        if forward_ready && self.forward_scroll_to_preview(at_top, col, row) {
            self.preview_autoscroll_at = Some(now);
            return true;
        }
        false
    }

    /// Shift the preview scroll offset by `delta` lines (positive scrolls toward older
    /// output), clamped to the captured window, returning whether it moved. Factored out
    /// of the wheel handlers so the edge auto-scroll can move the pane without dragging
    /// the `handle_scroll_*` routing along.
    fn scroll_preview_offset(&mut self, delta: i32) -> bool {
        if self.selected_is_trashed() {
            let max = self
                .preview_text_view
                .total_lines
                .saturating_sub(self.preview_visible_rows);
            let new = self
                .retained_scroll_offset
                .saturating_add_signed(delta as isize)
                .min(max);
            let changed = new != self.retained_scroll_offset;
            self.retained_scroll_offset = new;
            return changed;
        }
        // Use the rendered output-body height the per-frame clamp uses
        // (`clamp_scroll_to_capture`), not `dimensions.1 - 1`, which over-counts the max
        // offset by a row: on an alternate-screen agent that phantom row oscillates
        // 0->1->0 every frame and, since it returns `true`, the caller never falls through
        // to the agent scroll-forward fallback.
        let visible_height = self.preview_visible_rows;
        let real_max = self
            .active_preview_cache()
            .captured_lines
            .saturating_sub(visible_height) as i32;
        let new = (self.preview_scroll_offset as i32 + delta).clamp(0, real_max) as u16;
        if new == self.preview_scroll_offset {
            return false;
        }
        self.preview_scroll_offset = new;
        true
    }

    /// Persist the final list size or finalize a preview selection for the caller to copy.
    ///
    /// True when a drag was in progress, so an `Up(Left)` that wasn't part of one causes
    /// no redraw.
    pub fn handle_drag_end(&mut self) -> bool {
        let Some(state) = self.drag_state.take() else {
            return false;
        };
        // The pointer is up, so edge auto-scroll stops; drop the tracked
        // position so a finalized highlight doesn't keep scrolling.
        self.preview_drag_pos = None;
        self.preview_autoscroll_at = None;
        match state {
            DragKind::ListDivider => {
                self.save_list_width();
            }
            DragKind::StackedListDivider => {
                self.save_list_height();
            }
            DragKind::PreviewSelect => {
                // A bare click collapses anchor == extent; treat it as no selection so a
                // stray click doesn't paint a 1x1 highlight or copy one character. A real
                // drag is finalized, and the next render captures the cells so the app
                // loop can write them to the clipboard.
                if let Some(sel) = self.preview_selection {
                    if sel.anchor == sel.extent {
                        if self.preview_click_seed == Some(self.preview_scroll_offset) {
                            self.preview_scroll_offset = 0;
                        }
                        self.preview_selection = None;
                    } else if let Some(s) = self.preview_selection.as_mut() {
                        s.finalized = true;
                        self.preview_copy_pending = true;
                    }
                }
                self.preview_click_seed = None;
            }
            // The offset was applied live on each move; the release just
            // ends the gesture. Nothing to persist (scroll is view state).
            DragKind::SettingsScrollbar => {}
        }
        true
    }

    /// Whether `drag_state` is a PreviewSelect rather than a divider drag or nothing. The
    /// Down(Left) handler in `app.rs` uses it to tell which `handle_drag_start` installed.
    pub fn is_preview_select_dragging(&self) -> bool {
        matches!(self.drag_state, Some(DragKind::PreviewSelect))
    }

    /// Join the text under the current preview selection into a tmux-style flow string,
    /// called from `paint_preview_selection` on the render after `handle_drag_end`.
    ///
    /// The selection is anchored to absolute scrollback lines, so this reads the active
    /// cache's parsed `Text` rather than the visible frame buffer: the buffer holds only
    /// the current page, while the cache holds the whole captured window. Each line is
    /// laid back out into a one-row buffer at the pane width so column slicing handles
    /// wide chars and truncation as the on-screen render did.
    pub(super) fn extract_preview_selection_text(&self) -> Option<String> {
        let sel = self.preview_selection?;
        let view = self.preview_text_view;
        let width = view.pane.width;
        if width == 0 || view.total_lines == 0 {
            return None;
        }
        // Retained copy borrows the painted projection; live previews rebuild their line source.
        let retained = self
            .selected_session
            .as_deref()
            .and_then(|id| self.get_instance(id))
            .filter(|inst| inst.is_trashed());
        let structured_lines = if retained.is_none() {
            self.structured_preview
                .as_ref()
                .filter(|_| self.structured_transcript_painted)
                .map(|view| view.selection_text(width))
        } else {
            None
        };
        let lines = if let Some(inst) = retained {
            self.retained_preview
                .as_ref()
                .filter(|view| view.matches(inst))?
                .rendered_text(width)?
        } else {
            match structured_lines.as_ref() {
                Some(text) => text,
                None => self.active_preview_cache().parsed_text.as_ref()?,
            }
        };
        // Resolve `from_bottom` distances against the same `total_lines` the renderer used
        // this frame, so the copied range matches the painted highlight cell for cell.
        let ((start_col, start_line), (end_col, end_line)) = sel.ordered_abs(view);
        if start_line == end_line && start_col == end_col {
            return None;
        }
        let mut out = String::new();
        for line_idx in start_line..=end_line {
            let from = if line_idx == start_line { start_col } else { 0 };
            let to_excl = if line_idx == end_line {
                end_col.saturating_add(1).min(width)
            } else {
                width
            };
            if let Some(line) = lines.lines.get(line_idx) {
                if to_excl > from {
                    // Trim only trailing whitespace: a selection over indented code keeps
                    // its indentation, while right-edge padding doesn't bloat the paste.
                    let slice = slice_line_columns(line, from, to_excl, width);
                    out.push_str(slice.trim_end());
                }
            }
            if line_idx < end_line {
                out.push('\n');
            }
        }
        if out.chars().all(char::is_whitespace) {
            return None;
        }
        Some(out)
    }

    /// Drain the text captured on the last render that painted a finalized preview
    /// selection. `Some` exactly once per finalized drag; `App` calls it after the draw.
    pub fn take_preview_copy_text(&mut self) -> Option<String> {
        self.preview_copy_text.take()
    }

    /// Discard any in-flight preview selection, so interacting with the TUI dismisses the
    /// highlight. True when state changed, so the caller can redraw.
    pub fn clear_preview_selection(&mut self) -> bool {
        if self.preview_selection.take().is_some() {
            // Cancel any in-progress drag too, so the next Up(Left) can't re-finalize a
            // stale selection and the edge auto-scroll stops chasing a cleared one.
            if matches!(self.drag_state, Some(DragKind::PreviewSelect)) {
                self.drag_state = None;
            }
            self.preview_drag_pos = None;
            self.preview_autoscroll_at = None;
            // A pending capture from an earlier finalized drag is moot once the selection
            // is gone.
            self.preview_copy_pending = false;
            self.preview_copy_text = None;
            true
        } else {
            false
        }
    }

    /// Dispatch the Submit branch of a confirm dialog. `Some(Action)` for confirm actions
    /// that emit a TUI action (`stop_session`, `quit_during_creation`); side-effect-only
    /// actions run inline and return `None`. Shared by the keyboard Enter path and the
    /// mouse-click path so both produce the same end state.
    pub(super) fn dispatch_confirm_submit(&mut self, action: &str) -> Option<Action> {
        match action {
            "delete_group" => {
                if let Err(e) = self.delete_selected_group(&GroupDeleteOptions::default()) {
                    self.info_dialog =
                        Some(InfoDialog::new("Could Not Delete Group", &e.to_string()));
                }
                None
            }
            "archive_group" => {
                if let Err(e) = self.archive_selected_group() {
                    self.info_dialog =
                        Some(InfoDialog::new("Could Not Archive Group", &e.to_string()));
                }
                None
            }
            "archive_unused" => {
                if let Err(e) = self.archive_unused() {
                    tracing::warn!(target: "tui.input", "unused sessions not archived: {e:#}");
                    self.info_dialog = Some(InfoDialog::new(
                        "Could Not Archive Sessions",
                        "Nothing was archived, because AoE is reconnecting or still working on another change. Wait a moment, then try again.",
                    ));
                }
                None
            }
            "stop_marking_unused" => {
                self.save_unused_setting(crate::session::config::UnusedSessions::Off);
                None
            }
            "stop_session" => match self.pending_stop_session.take() {
                Some(StopIntent::Ordinary(id)) => Some(Action::StopSession(id)),
                Some(StopIntent::Recovery { id, expected }) => {
                    let admitted = self.session_feed.current_observation_applied()
                        && self.session_feed.can_submit(&id)
                        && self
                            .session_feed
                            .applied_session(&id)
                            .and_then(|row| row.recovery.as_ref())
                            .is_some_and(|current| {
                                current.expected == expected && current.actions.stop
                            });
                    if admitted {
                        Some(Action::StopSession(id))
                    } else {
                        self.info_dialog = Some(InfoDialog::new(
                            "Recovery Selection Changed",
                            "Stop was not submitted. Reopen the current diagnostic before choosing another action.",
                        ));
                        None
                    }
                }
                None => None,
            },
            "approve_suggestion_hooks" => {
                self.suggestions_feed.approve_held_trust();
                None
            }
            "suggestion_auto_start" => {
                let turned = self.suggestions_feed.confirm_auto_start();
                if let Some(view) = &mut self.suggestions_view {
                    match turned {
                        Ok(()) => view.set_notice("Turning on auto start…"),
                        Err(reason) => view.set_error(reason),
                    }
                }
                None
            }
            "suggestion_pre_trust" => {
                let turned = self.suggestions_feed.turn_on_pre_trust();
                if let Some(view) = &mut self.suggestions_view {
                    match turned {
                        Ok(()) => view.set_notice("Turning on pre-trust…"),
                        Err(reason) => view.set_error(reason),
                    }
                }
                None
            }
            "copy_undelivered_prompt" => {
                if let Some(text) = self.undelivered_prompt.take() {
                    crate::tui::clipboard::copy_to_clipboard(&text);
                    self.flash_status("Prompt copied");
                }
                None
            }
            "resume_reveal" => {
                if let Some(intent) = self.retained_reveal.take() {
                    if let Err(error) = self.continue_reveal(intent) {
                        self.info_dialog = Some(InfoDialog::sized_to_fit(
                            "Session Not Revealed",
                            &error.to_string(),
                        ));
                    }
                }
                None
            }
            "resolve_namespace_indeterminate" => {
                match self.session_feed.resolve_namespace_indeterminate() {
                    Ok(()) => {
                        self.namespace_unknown_message = None;
                        self.promote_next_indeterminate();
                        self.offer_retained_reveal();
                    }
                    Err(error) => {
                        self.info_dialog = Some(InfoDialog::new(
                            "Namespace Quarantine Retained",
                            &format!(
                                "{error}\n\nReopen with Ctrl+K: Resolve unknown runtime change."
                            ),
                        ))
                    }
                }
                None
            }
            "resolve_indeterminate" => {
                if let Some(id) = self.pending_indeterminate_resolution.take() {
                    if let Err(error) = self.session_feed.resolve_indeterminate(&id) {
                        self.info_dialog = Some(InfoDialog::new(
                            "Quarantine Retained",
                            &format!("{error}\n\nReopen resolution with Ctrl+K: Resolve unknown runtime change."),
                        ));
                        return None;
                    }
                    if let Some(at) = self
                        .pending_indeterminate_queue
                        .iter()
                        .position(|(queued, _)| *queued == id)
                    {
                        self.pending_indeterminate_queue.remove(at);
                    }
                }
                self.promote_next_indeterminate();
                None
            }
            "adopt_legacy_tool" => {
                if let Err(error) = self.confirm_legacy_tool_preparation() {
                    self.info_dialog = Some(InfoDialog::new(
                        "Legacy Tool Adoption Failed",
                        &error.to_string(),
                    ));
                }
                None
            }
            "restart_plugin_view" => {
                if let Some(page) = self.pending_page_restart.take() {
                    self.exit_live_send_if_active();
                    self.open_plugin_view(&page, PageIntent::Live, true, None);
                }
                None
            }
            "stop_auxiliary" => {
                // Stopping an auxiliary target is a lifecycle mutation, so it
                // goes through the runtime like every other one; this process
                // does not kill it itself.
                if let Some((session_id, target)) = self.pending_stop_auxiliary.take() {
                    if self
                        .get_instance(&session_id)
                        .is_none_or(|inst| inst.is_trashed())
                        || self
                            .session_feed
                            .applied_session(&session_id)
                            .is_some_and(|row| row.trashed_at.is_some())
                    {
                        return None;
                    }
                    if let Err(error) = self.session_feed.submit(
                        session_id,
                        crate::daemon::SessionMutation::StopAuxiliary(target),
                    ) {
                        self.info_dialog = Some(InfoDialog::new("Stop failed", &error.to_string()));
                    }
                }
                None
            }
            "force_remove_session" => {
                if let Some((session_id, generation)) = self.pending_force_remove_session.take() {
                    if let Err(error) = self.force_remove_session(&session_id, generation) {
                        self.info_dialog = Some(InfoDialog::new(
                            "Could Not Forget Purge",
                            &error.to_string(),
                        ));
                    }
                }
                None
            }
            "trash_session" => {
                self.reconcile_trash_confirmation();
                if let Some(target) = self.pending_trash_session.take() {
                    if self.trash_confirmation_is_current(&target) {
                        self.trash_session_by_id_at_epoch(&target.session_id, target.epoch);
                    }
                }
                None
            }
            "empty_trash" => {
                let checked = std::mem::take(&mut self.confirm_checked);
                self.empty_trash_all(
                    checked.contains(&EMPTY_TRASH_FORCE_FAILED),
                    checked.contains(&EMPTY_TRASH_DROP_FAILED),
                );
                None
            }
            "pull_sandbox_image" => self.pending_image_pull.take().map(Action::SpawnImagePull),
            "switch_view" => {
                let pending = self.pending_switch_view_session.take()?;
                // The row may have changed view while the dialog was open (for example
                // a switch completed in the Web dashboard). Reject the stale
                // confirmation instead of reversing it from the updated row.
                if self.session_switch_view_target(&pending.session_id)
                    != Some(!pending.to_structured)
                {
                    self.flash_status("The Session's view changed. Nothing was switched.");
                    return None;
                }
                Some(Action::SwitchSessionView(
                    pending.session_id,
                    pending.to_structured,
                    pending.terminal_request,
                ))
            }
            "quit_during_creation" => Some(Action::Quit),
            "quit" => Some(Action::Quit),
            _ => None,
        }
    }

    /// Offer to pull the newer sandbox image the registry check surfaced. The image is
    /// stashed in `pending_image_pull` because `ConfirmDialog` carries only an action
    /// string; the Submit handler reads it back.
    pub(crate) fn prompt_pull_sandbox_image(&mut self, image: String) {
        if self.confirm_dialog.is_some() {
            return;
        }
        self.pending_image_pull = Some(image.clone());
        self.confirm_dialog = Some(
            ConfirmDialog::new(
                "Update sandbox image",
                &format!(
                    "Pull the latest {image}? This downloads the new image and uses it for new sandbox sessions."
                ),
                "pull_sandbox_image",
            )
            .neutral(),
        );
    }

    /// Confirm before permanently purging every trashed session. The purge is
    /// irreversible, so it keeps the destructive red tone; an already-empty trash gets an
    /// info dialog instead of a confirm that would delete nothing. Rows whose last delete
    /// failed get an opt-in escalation: forced delete, then removal from aoe.
    pub(super) fn prompt_empty_trash(&mut self) {
        let mut count = 0;
        let mut failed = 0;
        let mut failed_forced = 0;
        for inst in self.instances.values().filter(|i| {
            i.is_trashed()
                && self
                    .active_profile
                    .as_ref()
                    .is_none_or(|profile| *profile == i.source_profile)
        }) {
            count += 1;
            match self.failed_delete_forced(inst) {
                Some(false) => failed += 1,
                Some(true) => failed_forced += 1,
                None => {}
            }
        }
        if count == 0 {
            self.info_dialog = Some(InfoDialog::new(
                "Trash is empty",
                "There are no trashed sessions to delete.",
            ));
            return;
        }
        let noun = if count == 1 { "session" } else { "sessions" };
        let mut message =
            format!("Permanently delete {count} trashed {noun}? This cannot be undone.");
        if failed_forced > 0 {
            message.push_str(
                "\n\nRemoving from aoe skips cleanup: worktrees and branches stay on disk.",
            );
        }
        let mut dialog = ConfirmDialog::new("Empty Trash", &message, "empty_trash");
        if failed > 0 {
            dialog = dialog.checkbox(
                EMPTY_TRASH_FORCE_FAILED,
                &format!("Force delete {failed} that failed before"),
            );
        }
        if failed_forced > 0 {
            dialog = dialog.checkbox(
                EMPTY_TRASH_DROP_FAILED,
                &format!("Remove {failed_forced} from aoe that failed a forced delete"),
            );
        }
        self.confirm_dialog = Some(dialog);
    }

    /// Confirm before archiving every active session under the focused group: a whole
    /// project at once is a bigger hammer than a single-row `z`. Archiving is reversible,
    /// hence the neutral tone. Silent no-op when the group has nothing active left.
    pub(super) fn prompt_archive_selected_group(&mut self) {
        let Some(group_path) = self.selected_group.clone() else {
            return;
        };
        let ids = self.active_sessions_in_selected_group();
        let count = ids.len();
        if count == 0 {
            return;
        }
        // Pin the set the count describes: status buckets reshuffle while the dialog is open.
        self.pending_archive_group_ids = Some(ids);
        // Name the scope and show the full path, or nested groups sharing a leaf segment
        // would be ambiguous.
        let (title, scope) = match self.group_by {
            crate::session::config::GroupByMode::Project => ("Archive repository", "repository"),
            crate::session::config::GroupByMode::Group => ("Archive group", "group"),
        };
        let noun = if count == 1 { "session" } else { "sessions" };
        self.confirm_dialog = Some(
            ConfirmDialog::new(
                title,
                &format!(
                    "Archive all {count} {noun} in {scope} \"{}\"?",
                    crate::session::project_group_display_name(&group_path)
                ),
                "archive_group",
            )
            .neutral(),
        );
    }

    /// Discard unsaved Settings changes and restore the saved config theme.
    /// Both keyboard confirmation and clicking `[Yes]` must undo live previews.
    pub(super) fn discard_settings_changes(&mut self) -> Action {
        if let Some(ref mut settings) = self.settings_view {
            settings.force_close();
        }
        self.settings_view = None;
        self.confirm_dialog = None;
        self.settings_close_confirm = false;
        // Theme is a global preference, not profile-merged: revert any live
        // preview to the saved global theme so boot and Settings agree.
        Action::SetTheme(crate::session::config::resolve_theme_name())
    }

    pub fn handle_dialog_click(&mut self, col: u16, row: u16) -> bool {
        if self.reconcile_delete_confirmation() {
            return true;
        }
        if let Some(serve) = &mut self.serve_view {
            let key = serve.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        // The confirm dialog floats over settings, so it wins click routing the same way
        // the keyboard path checks `settings_close_confirm` before `settings_view`;
        // otherwise a click on Yes / No goes into settings and never reaches the modal.
        if let Some(dialog) = &mut self.welcome_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                self.pending_dialog_click_action = self.apply_welcome_result(result);
            }
            return true;
        }
        if let Some(dialog) = &mut self.unified_delete_dialog {
            if let Some(result) = dialog.dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.unified_delete_dialog = None;
                    }
                    DialogResult::Submit(options) => match self.submit_session_delete(&options) {
                        Ok(()) => self.unified_delete_dialog = None,
                        Err(error) => {
                            self.info_dialog = Some(InfoDialog::new(
                                "Could Not Delete Session",
                                &error.to_string(),
                            ))
                        }
                    },
                }
                return true;
            }
            // A click inside the dialog that missed every hit rect (title, border) is
            // swallowed so the list underneath doesn't shift selection.
            return true;
        }
        if let Some(dialog) = &mut self.tips_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.tips_dialog = None;
                    }
                    DialogResult::Submit(outcome) => {
                        self.tips_dialog = None;
                        self.persist_tips_outcome(outcome);
                    }
                }
            }
            // Swallow every click while the overlay is open so it can't fall
            // through to the list underneath.
            return true;
        }
        // These follow-ups to a new-session submit float over the still-open
        // dialog, so they route first, matching `handle_key`.
        if let Some(offer) = self
            .extension_install_dialog
            .as_ref()
            .map(|dialog| dialog.offer().clone())
        {
            let result = self
                .extension_install_dialog
                .as_mut()
                .and_then(|dialog| dialog.handle_click(col, row));
            if let Some(result) = result {
                let data = self.pending_extension_install_data.take();
                match result {
                    DialogResult::Continue => {}
                    // Skipping is an answer, not a cancelled session.
                    DialogResult::Cancel => {
                        self.extension_install_dialog = None;
                        if let Some(data) = data {
                            self.record_extension_skip(&offer, data);
                        }
                    }
                    DialogResult::Submit(_) => {
                        self.extension_install_dialog = None;
                        if let Some(data) = data {
                            self.install_companion_extension(&offer, data);
                        }
                    }
                }
            }
            return true;
        }
        if let Some(dialog) = &self.hooks_install_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.hooks_install_dialog = None;
                        self.pending_hooks_install_data = None;
                    }
                    DialogResult::Submit(_) => {
                        match crate::session::config::update_app_state(|state| {
                            state.has_acknowledged_agent_hooks = true;
                        }) {
                            Ok(()) => {
                                self.hooks_install_dialog = None;
                                if let Some(data) = self.pending_hooks_install_data.take() {
                                    self.pending_dialog_click_action =
                                        self.offer_companion_extension(data);
                                }
                            }
                            Err(e) => {
                                tracing::warn!(target: "tui.input", "Failed to save config: {e}")
                            }
                        }
                    }
                }
            }
            return true;
        }
        if let Some(dialog) = &mut self.volume_ignores_glob_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                let dont_ask_again = dialog.dont_ask_again();
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.volume_ignores_glob_dialog = None;
                        self.pending_volume_ignores_glob_data = None;
                    }
                    DialogResult::Submit(_) => {
                        self.volume_ignores_glob_dialog = None;
                        if dont_ask_again {
                            self.persist_volume_ignores_globs_ack();
                        }
                        if let Some(data) = self.pending_volume_ignores_glob_data.take() {
                            self.pending_dialog_click_action = self.continue_session_creation(data);
                        }
                    }
                }
            }
            return true;
        }
        if let Some((dialog, _)) = self
            .create_hook_failed
            .as_ref()
            .filter(|_| self.info_dialog.is_none())
        {
            if let Some(result) = dialog.handle_click(col, row) {
                self.resolve_create_hook_failed(result);
            }
            return true;
        }
        if let Some(dialog) = &self.repo_trust_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => self.cancel_repo_trust(),
                    DialogResult::Submit(action) => {
                        self.pending_dialog_click_action = self.submit_repo_trust(action);
                    }
                }
            }
            return true;
        }
        if self.new_dialog.is_some() && self.handle_info_dialog_click(col, row) {
            return true;
        }
        if let Some(dialog) = &mut self.new_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                self.pending_dialog_click_action = self.apply_new_dialog_result(result);
            }
            // Swallow every click while the dialog is open so the list and
            // preview underneath don't react.
            return true;
        }
        if self.settings_view.is_none() {
            if let Some(view) = &mut self.diff_view {
                view.handle_click(col, row);
                self.drain_pending_diff_override();
                return true;
            }
        }
        if let Some(dialog) = &mut self.confirm_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                let action = dialog.action().to_string();
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.confirm_dialog = None;
                        self.pending_indeterminate_resolution = None;
                        self.pending_stop_session = None;
                        self.pending_stop_auxiliary = None;
                        self.pending_legacy_tool_preparation = None;
                        self.pending_force_remove_session = None;
                        self.pending_trash_session = None;
                        self.pending_image_pull = None;
                        self.pending_archive_group_ids = None;
                        // Mirrors the keyboard route: Cancel means "don't discard", so
                        // settings stays open and `settings_close_confirm` resets.
                        self.settings_close_confirm = false;
                    }
                    DialogResult::Submit(()) => {
                        let dont_ask_again = dialog.dont_ask_again();
                        self.confirm_checked = dialog.checked_keys();
                        self.confirm_dialog = None;
                        if self.settings_close_confirm {
                            // Discard runs the keyboard path's exact sequence, theme
                            // revert included; without it a mouse discard stranded a live
                            // theme preview until the next restart.
                            self.pending_dialog_click_action =
                                Some(self.discard_settings_changes());
                        } else {
                            if dont_ask_again {
                                self.apply_confirm_dont_ask_again(&action);
                            }
                            self.pending_dialog_click_action =
                                self.dispatch_confirm_submit(&action);
                        }
                    }
                }
            }
            // Always swallow clicks while the confirm dialog is open.
            return true;
        }
        if let Some(view) = &mut self.settings_view {
            // A press on the fields-panel scrollbar begins a grab-drag: seed the drag
            // state and jump to the pressed row so later Drag(Left) events map to the bar.
            // Must precede handle_click so the bar column isn't a field miss; assigning
            // `drag_state` ends the `view` borrow, hence the split into hit test and
            // follow-up.
            if view.hit_scrollbar(col, row) {
                view.scrollbar_drag_to_row(row);
                self.drag_state = Some(DragKind::SettingsScrollbar);
                return true;
            }
            // Settings is a full-screen takeover, so every click inside the area is for
            // it, hit or miss; `handle_click` mutates focus on hits and returns None
            // otherwise, and the click is swallowed either way.
            let _ = view.handle_click(col, row);
            return true;
        }
        if self.handle_info_dialog_click(col, row) {
            return true;
        }
        if let Some(view) = &mut self.connections_view {
            if let Some(DialogResult::Submit(())) = view.handle_click(col, row) {
                self.connections_view = None;
                self.open_serve();
            }
            return true;
        }
        if let Some(dialog) = &self.update_confirm_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.update_confirm_dialog = None;
                    }
                    DialogResult::Submit(()) => {
                        let method = dialog.method.clone();
                        let version = dialog.latest_version.clone();
                        self.update_confirm_dialog = None;
                        self.pending_dialog_click_action =
                            Some(Action::SpawnUpdate(method, version));
                    }
                }
            }
            return true;
        }
        if let Some(dialog) = &self.changelog_dialog {
            if let Some(DialogResult::Submit(())) = dialog.handle_click(col, row) {
                self.changelog_dialog = None;
            }
            return true;
        }
        if let Some(dialog) = &mut self.snooze_duration_dialog {
            if let Some(DialogResult::Submit(minutes)) = dialog.handle_click(col, row) {
                self.submit_snooze_duration(minutes);
            }
            return true;
        }
        if self.session_filter_dialog.is_some() {
            let result = self
                .session_filter_dialog
                .as_mut()
                .map(|dialog| dialog.handle_click(col, row));
            self.sync_session_filter();
            if !matches!(result, Some(DialogResult::Continue)) {
                self.close_session_filter();
            }
            return true;
        }
        if let Some(dialog) = &self.no_agents_dialog {
            if let Some(DialogResult::Submit(action)) = dialog.handle_click(col, row) {
                match action {
                    NoAgentsAction::Recheck => {
                        self.pending_dialog_click_action = Some(Action::RecheckAgents);
                    }
                    NoAgentsAction::Quit => {
                        self.no_agents_dialog = None;
                        self.pending_dialog_click_action = Some(Action::Quit);
                    }
                }
            }
            return true;
        }
        if let Some(picker) = &mut self.tool_picker_dialog {
            match picker.handle_click(col, row) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.tool_picker_dialog = None;
                }
                DialogResult::Submit(tool_name) => {
                    self.tool_picker_dialog = None;
                    self.pending_dialog_click_action = self.activate_tool(tool_name, false);
                }
            }
            return true;
        }
        if let Some(picker) = &mut self.plugin_link_picker_dialog {
            let result = picker.handle_click(col, row);
            match result {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.plugin_link_picker_dialog = None;
                }
                DialogResult::Submit(idx) => self.submit_plugin_link(idx),
            }
            return true;
        }
        if let Some(dialog) = &mut self.group_delete_options_dialog {
            if let Some(result) = dialog.handle_click(col, row) {
                match result {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.group_delete_options_dialog = None;
                    }
                    DialogResult::Submit(options) => {
                        let result = self.delete_selected_group(&options);
                        match result {
                            Ok(()) => self.group_delete_options_dialog = None,
                            Err(error) => {
                                self.info_dialog = Some(InfoDialog::new(
                                    "Could Not Delete Group",
                                    &error.to_string(),
                                ))
                            }
                        }
                    }
                }
            }
            return true;
        }
        if let Some(dialog) = &mut self.rename_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.worktree_name_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.sandbox_login_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.mcp_login_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.new_group_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.restart_dialog {
            let _ = dialog.handle_click(col, row);
            return true;
        }
        if let Some(dialog) = &mut self.attach_project_dialog {
            match dialog.handle_click(col, row) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.attach_project_dialog = None;
                }
                DialogResult::Submit(project) => {
                    let id = dialog.session_id().to_string();
                    self.attach_project_dialog = None;
                    self.finish_add_project(&id, &project);
                }
            }
            return true;
        }

        if let Some(dialog) = &mut self.sort_picker_dialog {
            match dialog.handle_click(col, row) {
                DialogResult::Continue => {}
                // The sort picker has no action entry.
                DialogResult::Cancel | DialogResult::Submit(Pick::Action) => {
                    self.sort_picker_dialog = None;
                }
                DialogResult::Submit(Pick::Option(order)) => {
                    self.sort_picker_dialog = None;
                    self.apply_sort_order(order);
                }
            }
            return true;
        }
        if let Some(dialog) = &mut self.group_picker_dialog {
            match dialog.handle_click(col, row) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.group_picker_dialog = None;
                }
                DialogResult::Submit(Pick::Option(mode)) => {
                    self.group_picker_dialog = None;
                    if mode != self.group_by {
                        self.apply_group_by(mode);
                    }
                }
                DialogResult::Submit(Pick::Action) => {
                    self.group_picker_dialog = None;
                    self.open_new_group_dialog();
                }
            }
            return true;
        }
        if let Some(dialog) = &mut self.project_session_picker_dialog {
            match dialog.handle_click(col, row) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.project_session_picker_dialog = None;
                }
                DialogResult::Submit(path) => {
                    self.project_session_picker_dialog = None;
                    self.open_new_session_dialog();
                    if let Some(d) = &mut self.new_dialog {
                        d.set_path(path);
                    }
                }
            }
            return true;
        }
        if let Some(palette) = &mut self.command_palette {
            match palette.handle_click(col, row) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.command_palette = None;
                }
                DialogResult::Submit(action) => {
                    self.command_palette = None;
                    // No `update_info` here: the mouse handler doesn't thread it
                    // through, and the palette commands that use it are
                    // keyboard-only, so the fallback is harmless.
                    self.pending_dialog_click_action = self.dispatch_palette_action(action, None);
                }
            }
            return true;
        }
        if let Some(dialog) = &mut self.skills_manager_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.plugin_manager_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.projects_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &mut self.profile_picker_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if let Some(dialog) = &self.send_message_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if self.agent_question_dialog.is_some() {
            return true;
        }
        if let Some(dialog) = &self.permission_response_dialog {
            let key = dialog.handle_click(col, row);
            self.press_dialog_key(key);
            return true;
        }
        if self.show_help {
            // The overlay has no targets; a click closes it like Esc.
            self.press_dialog_key(Some(KeyEvent::from(KeyCode::Esc)));
            return true;
        }
        // Other dialogs swallow clicks through the `has_dialog()` gates in the list,
        // preview and divider handlers.
        false
    }

    /// Act on the first-run welcome. Any answer, even Skip, ends first run on both surfaces
    /// through the Daemon's setup record; Start opens the new-session form or hands off to
    /// the dashboard.
    pub(super) fn apply_welcome_result(&mut self, result: DialogResult<Surface>) -> Option<Action> {
        if matches!(result, DialogResult::Continue) {
            return None;
        }
        self.welcome_dialog = None;
        // The gate reads the local state file, so the answer sticks even if the Daemon
        // misses the setup patches below.
        if let Err(e) = update_app_state(|state| state.has_seen_welcome = true) {
            tracing::warn!(target: "tui.input", error = %e, "Failed to mark the welcome answered");
        }
        let DialogResult::Submit(surface) = result else {
            crate::tui::first_run::report(serde_json::json!({ "deferred": true }));
            return None;
        };
        let project_path = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        match surface {
            Surface::Terminal => {
                crate::tui::first_run::report_terminal_pick(project_path);
                self.open_new_session_dialog();
                None
            }
            Surface::Browser => {
                self.browser_handoff = Some(crate::tui::first_run::BrowserHandoff { project_path });
                Some(Action::Quit)
            }
        }
    }

    fn handle_info_dialog_click(&mut self, col: u16, row: u16) -> bool {
        let Some(dialog) = &self.info_dialog else {
            return false;
        };
        if let Some(DialogResult::Cancel) = dialog.handle_click(col, row) {
            self.dismiss_info_dialog();
        }
        true
    }

    /// Act on a new-session dialog result, from a key or a click.
    fn apply_new_dialog_result(&mut self, result: DialogResult<NewSessionData>) -> Option<Action> {
        match result {
            DialogResult::Continue => None,
            DialogResult::Cancel => {
                // A cancelled form drops a pending offer request or a sent answer;
                // its result must not create a session.
                self.pending_extension_offer = None;
                self.pending_extension_decision = None;
                // If creation is pending, mark it as cancelled
                if self.is_creation_pending() {
                    self.cancel_creation();
                } else {
                    if let Some(dialog) = self.new_dialog.take() {
                        dialog.remember_choices();
                    }
                    // Backing out of `n` with a selection is the most contextual
                    // moment for the new-from-selection tip; queue it (a no-op until
                    // earned). Submit skips the pop so creation isn't interrupted and
                    // the badge still carries it. See #2262.
                    self.queue_earned_tip_pop();
                }
                None
            }
            // The creation already continues once the sent answer is saved.
            DialogResult::Submit(_) if self.pending_extension_decision.is_some() => None,
            DialogResult::Submit(data) => {
                if self.refuse_missing_creation_profile(&data.profile) {
                    return None;
                }
                // Check if the tool uses hooks and user hasn't acknowledged yet
                let tool_name = self.tool_or_default(&data.tool, &data.profile);

                let resolved_config = crate::session::host_hook_disclosure_config_with_repo(
                    &data.profile,
                    std::path::Path::new(&data.path),
                );
                // The wizard's command field wins over the config, the same
                // order the builder applies, so the dialog describes this
                // session and not the one the config would produce.
                let command = if data.command_override.is_empty() {
                    resolved_config.session.launch_command_for(&tool_name)
                } else {
                    data.command_override.clone()
                };
                let config = crate::session::config::load_config().ok().flatten();
                let hooks_enabled = resolved_config.session.agent_hooks;
                let acknowledged = config
                    .as_ref()
                    .map(|c| c.app_state.has_acknowledged_agent_hooks)
                    .unwrap_or(false);
                // A sandboxed session stages its hooks in its own container
                // config and the launch gate never asks, so asking here
                // would consent to a write that cannot happen.
                let dialog_for = |hook_agent: &crate::agents::AgentDef| {
                    (!data.sandbox
                        && crate::agents::hook_install_required(hook_agent, hooks_enabled)
                        && !acknowledged)
                        .then(|| HooksInstallDialog::new(&tool_name, hook_agent, &resolved_config))
                };
                let dialog = match crate::session::host_hook_declared_agent(
                    &tool_name,
                    &command,
                    &resolved_config.session,
                ) {
                    Some(declared) => declared.with_definition(dialog_for).flatten(),
                    None => crate::session::host_hook_agent(
                        &tool_name,
                        &command,
                        &resolved_config.session,
                    )
                    .and_then(dialog_for),
                };
                if let Some(dialog) = dialog {
                    self.hooks_install_dialog = Some(dialog);
                    self.pending_hooks_install_data = Some(data);
                    return None;
                }

                self.offer_companion_extension(data)
            }
        }
    }

    /// Replay a click that a keyboard-driven dialog mapped to a key through
    /// `handle_key`, so mouse and keyboard share one result handler.
    fn press_dialog_key(&mut self, key: Option<KeyEvent>) {
        if let Some(key) = key {
            self.pending_dialog_click_action = self.handle_key(key, None);
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        update_info: Option<&crate::update::UpdateInfo>,
    ) -> Option<Action> {
        // A key is a context change: a pending native attachment was prepared
        // for the session, profile, view and terminal mode in force when it was
        // requested, so reconcile before the keystroke acts on any of them.
        self.reconcile_native_attachment();
        if key.code == KeyCode::Esc {
            self.cancel_native_attachment();
        }
        // Any keystroke drops a finalized preview selection: the highlight pins to cell
        // coords, so once the user does anything else the cells underneath can change and
        // it would point at unrelated content. Covers the live-send branch below too.
        self.clear_preview_selection();
        self.end_hover_preview();
        self.enforce_trash_read_only();
        if self.retained_reader_focused() && !self.has_non_live_send_overlay() {
            match key.code {
                KeyCode::Esc => {
                    self.retained_focus = None;
                }
                KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.retained_focus = None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.scroll_preview_offset(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scroll_preview_offset(-1);
                }
                KeyCode::PageUp => {
                    self.scroll_preview_offset(i32::from(PAGE_STEP));
                }
                KeyCode::PageDown => {
                    self.scroll_preview_offset(-i32::from(PAGE_STEP));
                }
                KeyCode::Home => self.retained_scroll_offset = usize::MAX,
                KeyCode::End => self.retained_scroll_offset = 0,
                _ => {}
            }
            return None;
        }

        // Handle serve view (full-screen takeover)
        if let Some(ref mut serve) = self.serve_view {
            match serve.handle_key(key) {
                ServeAction::Continue => return None,
                ServeAction::Stop(request) => {
                    if self.pending_dashboard_stop.is_none() {
                        self.pending_dashboard_stop =
                            Some(crate::tui::app::DashboardStopRequest::Operation(request));
                        return Some(Action::StopDashboard);
                    }
                    return None;
                }
                ServeAction::StopOwnedLaunch => {
                    if !matches!(self.dashboard_launch, Some(DashboardLaunch::Running { .. })) {
                        serve.refuse_stop();
                        return None;
                    }
                    if self.pending_dashboard_stop.is_none() {
                        self.pending_dashboard_stop =
                            Some(crate::tui::app::DashboardStopRequest::OwnedLaunch);
                        return Some(Action::StopDashboard);
                    }
                    return None;
                }
                ServeAction::Close => {
                    self.serve_view = None;
                    return None;
                }
            }
        }

        if !self.has_non_live_send_overlay()
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('k' | 'K'))
        {
            // The pane never sees this key, so a half-done permanent dismissal ends
            // here instead of outliving the palette.
            if let Some(view) = &mut self.suggestions_view {
                view.clear_forever_pending();
            }
            if let Some(selected) = self
                .suggestions_view
                .as_ref()
                .filter(|_| self.suggestions_focused)
                .map(|v| v.selected_key())
            {
                // Nothing selected (empty or loading list): nothing to open, no error.
                if let Some(key) = selected {
                    match self.open_source_command(&key) {
                        Some(command) => {
                            self.command_palette = Some(CommandPaletteDialog::new(vec![command]));
                        }
                        None => {
                            if let Some(view) = &mut self.suggestions_view {
                                view.set_error("This suggestion has no link to open");
                            }
                        }
                    }
                }
                return None;
            }
        }
        let overlay = self.has_non_live_send_overlay();
        // A key the pane never sees ends a half-done permanent dismissal.
        if !(self.suggestions_focused && !overlay) {
            if let Some(view) = &mut self.suggestions_view {
                view.clear_forever_pending();
            }
        }
        if let (Some(view), true, false) = (
            &mut self.suggestions_view,
            self.suggestions_focused,
            overlay,
        ) {
            let block = self.session_feed.mutation_block();
            match view.handle_key(
                key,
                block,
                &mut self.suggestions_feed,
                std::time::Instant::now(),
            ) {
                SuggestionsAction::Continue => {}
                SuggestionsAction::Unfocus => self.unfocus_suggestions(),
                SuggestionsAction::TurnOnPreTrust if !self.suggestions_feed.hold_pre_trust() => {
                    if let Some(view) = &mut self.suggestions_view {
                        view.set_error(
                            "Suggestions are not loaded, so pre-trust was not turned on.",
                        );
                    }
                }
                SuggestionsAction::ConfirmAutoStart {
                    provider_id,
                    criterion,
                    yolo,
                } => {
                    self.suggestions_feed
                        .hold_auto_start(provider_id, criterion);
                    let yolo = if yolo {
                        "\n\nThis kind runs in YOLO mode, so its suggestions are never auto started."
                    } else {
                        ""
                    };
                    self.confirm_dialog = Some(
                        ConfirmDialog::new(
                            "Turn on auto start",
                            &format!(
                                "Auto start launches an agent on text written by others (issue and PR content) with no human check.{yolo}\n\nRight away and from each refresh, this kind's suggestions start with their preset: up to {cap} per refresh, and {in_flight} running at once in a project. One with no single Start project, or whose hooks need a review, stays a suggestion with a note.\n\nTurn it on?",
                                cap = crate::plugin::suggestions::DEFAULT_CAP,
                                in_flight = crate::plugin::suggestions::DEFAULT_IN_FLIGHT,
                            ),
                            "suggestion_auto_start",
                        )
                        .neutral()
                        .buttons("Turn on auto start", "Cancel"),
                    );
                }
                SuggestionsAction::TurnOnPreTrust => {
                    self.confirm_dialog = Some(
                        ConfirmDialog::new(
                            "Turn on pre-trust",
                            "Claude Code asked whether to trust this folder, so the prompt was not typed.\n\nPre-trust starts each new Session's folder trusted. It also turns on the repository's own Claude Code settings file, so its hooks run without asking.\n\nTurn it on?",
                            "suggestion_pre_trust",
                        )
                        .neutral()
                        .buttons("Turn on pre-trust", "Cancel"),
                    );
                }
                // One retry continues at a time: a second would replace the first's.
                SuggestionsAction::TryAgain(..) if self.start_after_trash.is_some() => {
                    if let Some(view) = &mut self.suggestions_view {
                        view.set_error(
                            "Another Session is still moving to Trash. Try again once it has started.",
                        );
                    }
                }
                SuggestionsAction::TryAgain(key, session_id) => {
                    let epoch = self.session_feed.applied_epoch().map(str::to_owned);
                    let origin = self.suggestions_feed.origin();
                    if let Some(epoch) = epoch.filter(|_| self.trash_session_by_id(&session_id)) {
                        self.start_after_trash = Some(super::RetryAfterTrash {
                            session_id,
                            key,
                            epoch,
                            origin,
                        });
                        if let Some(view) = &mut self.suggestions_view {
                            view.set_notice(
                                "Moving the blocked Session to Trash, then starting again…",
                            );
                        }
                    }
                }
                SuggestionsAction::OpenSession(id) => match self.try_open_linked_session(&id) {
                    Ok(()) => self.unfocus_suggestions(),
                    Err(reason) => {
                        if let Some(view) = &mut self.suggestions_view {
                            view.set_error(reason);
                        }
                    }
                },
            }
            return None;
        }

        // Live-send capture normally wins over every other key handler: the home view is
        // a thin relay to the target pane, so dialog hotkeys, search and navigation
        // suspend until Ctrl+q. That holds while dialogs are keyboard-only, since
        // live-send swallows the hotkey. Once a non-live-send overlay is open (an
        // empty-sidebar click, a right-click menu), its keys must go to the overlay, or
        // the user sees a dialog whose Esc / Enter land on the session behind it.
        if self.live_send.is_some() && !self.has_non_live_send_overlay() {
            return self.handle_live_send_key(key);
        }

        // Handle unsaved changes confirmation for settings (shown over settings view)
        if self.settings_close_confirm {
            if let Some(dialog) = &mut self.confirm_dialog {
                match dialog.handle_key(key) {
                    DialogResult::Continue => return None,
                    DialogResult::Cancel => {
                        // User chose not to discard, go back to settings
                        self.confirm_dialog = None;
                        self.settings_close_confirm = false;
                        return None;
                    }
                    DialogResult::Submit(_) => {
                        // User chose to discard changes
                        return Some(self.discard_settings_changes());
                    }
                }
            }
        }

        // Handle settings view (full-screen takeover)
        if let Some(ref mut settings) = self.settings_view {
            match settings.handle_key(key) {
                SettingsAction::Continue => {
                    return None;
                }
                SettingsAction::Close => {
                    self.settings_view = None;
                    self.drop_telemetry_ask_if_answered();
                    // Refresh config-dependent state in case settings changed
                    self.refresh_from_config(crate::tui::home::ConfigRefreshOrigin::Interactive);
                    // Reload the theme from the global config (theme is a global
                    // preference, not profile-merged) so the repaint matches boot.
                    return Some(Action::SetTheme(
                        crate::session::config::resolve_theme_name(),
                    ));
                }
                SettingsAction::UnsavedChangesWarning => {
                    // Show confirmation dialog
                    self.confirm_dialog = Some(ConfirmDialog::new(
                        "Unsaved Changes",
                        "You have unsaved changes. Discard them?",
                        "discard_settings",
                    ));
                    self.settings_close_confirm = true;
                    return None;
                }
                SettingsAction::PreviewTheme(name) => {
                    return Some(Action::SetTheme(name));
                }
            }
        }

        // Handle diff view (full-screen takeover)
        if let Some(ref mut diff_view) = self.diff_view {
            let action = diff_view.handle_key(key);
            self.drain_pending_diff_override();
            match action {
                DiffAction::Continue => return None,
                DiffAction::Close => {
                    self.diff_view = None;
                    return None;
                }
                DiffAction::EditFile(path) => {
                    return Some(Action::EditFile(path));
                }
            }
        }

        // The right-click context menu routes before every other dialog so keys go to the
        // popup just opened. Submit dispatches through the shared helper, keeping the
        // keyboard and mouse paths aligned.
        if let Some(menu) = &mut self.context_menu {
            match menu.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.context_menu = None;
                }
                DialogResult::Submit(action) => {
                    self.dispatch_context_menu_action(action);
                }
            }
            return self.pending_dialog_click_action.take();
        }

        // Handle no-agents dialog (highest priority, blocks all interaction)
        if let Some(dialog) = &mut self.no_agents_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel | DialogResult::Submit(NoAgentsAction::Quit) => {
                    return Some(Action::Quit);
                }
                DialogResult::Submit(NoAgentsAction::Recheck) => {
                    return Some(Action::RecheckAgents);
                }
            }
            return None;
        }

        // The welcome and changelog dialogs take priority.
        if let Some(dialog) = &mut self.welcome_dialog {
            let result = dialog.handle_key(key);
            return self.apply_welcome_result(result);
        }

        if let Some(dialog) = &mut self.changelog_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel | DialogResult::Submit(_) => {
                    self.changelog_dialog = None;
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.tips_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.tips_dialog = None;
                }
                DialogResult::Submit(outcome) => {
                    self.tips_dialog = None;
                    self.persist_tips_outcome(outcome);
                }
            }
            return None;
        }

        if self.snooze_duration_dialog.is_none() || self.confirm_dialog.is_none() {
            if let Some(dialog) = &mut self.info_dialog {
                match dialog.handle_key(key) {
                    DialogResult::Continue => {}
                    DialogResult::Cancel | DialogResult::Submit(_) => {
                        self.dismiss_info_dialog();
                        if let Some(session_id) = self.pending_attach_after_warning.take() {
                            return Some(Action::AttachSession(session_id));
                        }
                    }
                }
                return None;
            }
        }

        if self.connections_view.is_some()
            && key.code == KeyCode::Char('r')
            && key.modifiers == KeyModifiers::NONE
        {
            if let Some(crate::tui::dialogs::DaemonAttention::VersionSkew(
                crate::tui::dialogs::SkewRemedy::Restart(daemon),
            )) = self.daemon_attention()
            {
                self.connections_view = None;
                return Some(Action::RestartDaemon(daemon));
            }
        }
        if let Some(view) = &mut self.connections_view {
            match view.handle_key(key, self.strict_hotkeys, std::time::Instant::now()) {
                DialogResult::Continue => {}
                DialogResult::Cancel => self.connections_view = None,
                DialogResult::Submit(()) => {
                    self.connections_view = None;
                    self.open_serve();
                    if let Some(serve) = &mut self.serve_view {
                        serve.opened_by(&key);
                    }
                }
            }
            return None;
        }

        // Command palette captures input ahead of the help overlay so its own
        // Esc/Enter/text keys reach it without going through the action match.
        if let Some(palette) = &mut self.command_palette {
            match palette.handle_key(key) {
                DialogResult::Continue => return None,
                DialogResult::Cancel => {
                    self.command_palette = None;
                    return None;
                }
                DialogResult::Submit(action) => {
                    self.command_palette = None;
                    return self.dispatch_palette_action(action, update_info);
                }
            }
        }

        // Handle tool picker dialog
        if let Some(picker) = &mut self.tool_picker_dialog {
            match picker.handle_key(key) {
                DialogResult::Continue => return None,
                DialogResult::Cancel => {
                    self.tool_picker_dialog = None;
                    return None;
                }
                DialogResult::Submit(tool_name) => {
                    self.tool_picker_dialog = None;
                    return self.activate_tool(tool_name, false);
                }
            }
        }

        if let Some(picker) = &mut self.plugin_link_picker_dialog {
            let result = picker.handle_key(key);
            match result {
                DialogResult::Continue => return None,
                DialogResult::Cancel => {
                    self.plugin_link_picker_dialog = None;
                    return None;
                }
                DialogResult::Submit(idx) => {
                    self.submit_plugin_link(idx);
                    return None;
                }
            }
        }

        if self.confirm_dialog.is_none() {
            if let Some(dialog) = &mut self.snooze_duration_dialog {
                match dialog.handle_key(key) {
                    DialogResult::Continue => {}
                    DialogResult::Cancel => {
                        self.snooze_duration_dialog = None;
                        self.pending_snooze_session = None;
                    }
                    DialogResult::Submit(minutes) => self.submit_snooze_duration(minutes),
                }
                return None;
            }
        }

        if self.session_filter_dialog.is_some() {
            let result = self
                .session_filter_dialog
                .as_mut()
                .map(|dialog| dialog.handle_key(key));
            self.sync_session_filter();
            if !matches!(result, Some(DialogResult::Continue)) {
                self.close_session_filter();
            }
            return None;
        }

        // Handle other dialog input
        if self.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Char('Q') => {
                    self.show_help = false;
                    self.help_scroll = 0;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    self.help_scroll = self.help_scroll.saturating_add(10);
                }
                KeyCode::PageUp => {
                    self.help_scroll = self.help_scroll.saturating_sub(10);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.help_scroll = 0;
                }
                KeyCode::End | KeyCode::Char('G') => {
                    // u16::MAX overshoots intentionally; HelpOverlay::render
                    // clamps to the actual max scroll for the current layout.
                    self.help_scroll = u16::MAX;
                }
                _ => {}
            }
            return None;
        }

        if let Some(dialog) = &mut self.extension_install_dialog {
            let result = dialog.handle_key(key);
            let offer = dialog.offer().clone();
            match result {
                DialogResult::Continue => {}
                // Skipping is an answer, not a cancelled session.
                DialogResult::Cancel => {
                    self.extension_install_dialog = None;
                    if let Some(data) = self.pending_extension_install_data.take() {
                        self.record_extension_skip(&offer, data);
                    }
                }
                DialogResult::Submit(_) => {
                    self.extension_install_dialog = None;
                    if let Some(data) = self.pending_extension_install_data.take() {
                        self.install_companion_extension(&offer, data);
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.hooks_install_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.hooks_install_dialog = None;
                    self.pending_hooks_install_data = None;
                }
                DialogResult::Submit(_) => {
                    match crate::session::config::update_app_state(|state| {
                        state.has_acknowledged_agent_hooks = true;
                    }) {
                        Ok(()) => {
                            self.hooks_install_dialog = None;
                            if let Some(data) = self.pending_hooks_install_data.take() {
                                return self.offer_companion_extension(data);
                            }
                        }
                        Err(e) => tracing::warn!(target: "tui.input", "Failed to save config: {e}"),
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.volume_ignores_glob_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.volume_ignores_glob_dialog = None;
                    self.pending_volume_ignores_glob_data = None;
                }
                DialogResult::Submit(_) => {
                    let dont_ask_again = dialog.dont_ask_again();
                    self.volume_ignores_glob_dialog = None;
                    if dont_ask_again {
                        self.persist_volume_ignores_globs_ack();
                    }
                    if let Some(data) = self.pending_volume_ignores_glob_data.take() {
                        return self.continue_session_creation(data);
                    }
                }
            }
            return None;
        }

        if let Some((dialog, _)) = &mut self.create_hook_failed {
            let result = dialog.handle_key(key);
            self.resolve_create_hook_failed(result);
            return None;
        }

        if let Some(dialog) = &mut self.repo_trust_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => self.cancel_repo_trust(),
                DialogResult::Submit(action) => return self.submit_repo_trust(action),
            }
            return None;
        }

        if let Some(result) = self
            .new_dialog
            .as_mut()
            .map(|dialog| dialog.handle_key(key))
        {
            return self.apply_new_dialog_result(result);
        }

        if let Some(dialog) = &mut self.confirm_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.confirm_dialog = None;
                    self.pending_indeterminate_resolution = None;
                    self.pending_stop_session = None;
                    self.pending_stop_auxiliary = None;
                    self.pending_legacy_tool_preparation = None;
                    self.pending_force_remove_session = None;
                    self.pending_trash_session = None;
                    self.pending_image_pull = None;
                    self.pending_archive_group_ids = None;
                }
                DialogResult::Submit(_) => {
                    let action = dialog.action().to_string();
                    let dont_ask_again = dialog.dont_ask_again();
                    self.confirm_checked = dialog.checked_keys();
                    self.confirm_dialog = None;
                    if dont_ask_again {
                        self.apply_confirm_dont_ask_again(&action);
                    }
                    if let Some(emit) = self.dispatch_confirm_submit(&action) {
                        return Some(emit);
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.unified_delete_dialog {
            match dialog.dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.unified_delete_dialog = None;
                }
                DialogResult::Submit(options) => match self.submit_session_delete(&options) {
                    Ok(()) => self.unified_delete_dialog = None,
                    Err(error) => {
                        self.info_dialog = Some(InfoDialog::new(
                            "Could Not Delete Session",
                            &error.to_string(),
                        ))
                    }
                },
            }
            return None;
        }

        if let Some(dialog) = &mut self.group_delete_options_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.group_delete_options_dialog = None;
                }
                DialogResult::Submit(options) => {
                    let result = self.delete_selected_group(&options);
                    match result {
                        Ok(()) => self.group_delete_options_dialog = None,
                        Err(error) => {
                            self.info_dialog = Some(InfoDialog::new(
                                "Could Not Delete Group",
                                &error.to_string(),
                            ))
                        }
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.rename_dialog {
            let mode = dialog.mode();
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.rename_dialog = None;
                    self.group_rename_context = None;
                }
                DialogResult::Submit(data) => {
                    let result = match mode {
                        RenameMode::Session => self.rename_selected(
                            &data.title,
                            data.group.as_deref(),
                            data.profile.as_deref(),
                            data.rename_branch,
                        ),
                        RenameMode::Group => self
                            .rename_selected_group(data.group.as_deref(), data.profile.as_deref()),
                    };
                    match result {
                        Ok(()) => self.rename_dialog = None,
                        Err(error) => {
                            self.info_dialog =
                                Some(InfoDialog::new("Could Not Rename", &error.to_string()))
                        }
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.worktree_name_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.worktree_name_dialog = None;
                }
                DialogResult::Submit(data) => {
                    match self.set_worktree_name_for_selected(&data.name, data.rename_branch) {
                        Ok(()) => self.worktree_name_dialog = None,
                        Err(error) => {
                            self.info_dialog = Some(InfoDialog::new(
                                "Edit Workdir Name Failed",
                                &error.to_string(),
                            ))
                        }
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.sandbox_login_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => self.close_sandbox_login(),
                DialogResult::Submit(request) => self.run_sandbox_login_request(request),
            }
            return None;
        }

        if let Some(dialog) = &mut self.mcp_login_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    dialog.abandon();
                    self.mcp_login_dialog = None;
                }
                DialogResult::Submit(crate::tui::dialogs::McpLoginRequest::CopyLink) => {
                    if let Some(url) = dialog.url().map(crate::cli::mcp::printable) {
                        crate::tui::clipboard::copy_to_clipboard(&url);
                        self.flash_status("copied the login link");
                    }
                }
                DialogResult::Submit(request) => dialog.dispatch(request),
            }
            return None;
        }

        if let Some(dialog) = &mut self.new_group_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => self.new_group_dialog = None,
                DialogResult::Submit(data) => match self.create_group_with_sessions(data) {
                    Ok(()) => self.new_group_dialog = None,
                    Err(error) => {
                        self.info_dialog =
                            Some(InfoDialog::new("New Group Failed", &error.to_string()))
                    }
                },
            }
            return None;
        }

        if let Some(dialog) = &mut self.restart_dialog {
            let transport_available = self
                .selected_session
                .as_deref()
                .is_some_and(|id| self.session_feed.can_submit(id));
            let current_recovery = self
                .selected_session
                .as_deref()
                .and_then(|id| self.session_feed.applied_session(id))
                .and_then(|row| row.recovery.as_ref())
                .filter(|_| self.session_feed.current_observation_applied());
            dialog.set_current_recovery(current_recovery, transport_available);
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.restart_dialog = None;
                }
                DialogResult::Submit(data) => {
                    self.restart_dialog = None;
                    let profile = data.profile.as_deref();
                    let tool = data.tool.as_deref();
                    let extra_args = data.extra_args.as_deref();
                    let command_override = data.command_override.as_deref();
                    let result = if let Some(recovery) = data.recovery {
                        self.restart_selected_recovery(recovery)
                    } else {
                        self.restart_selected_session(profile, tool, extra_args, command_override)
                    };
                    if let Err(e) = result {
                        tracing::warn!("Session restart refused: {e}");
                        self.info_dialog = Some(InfoDialog::new(
                            "Restart Failed",
                            &format!("Could not restart session: {e}"),
                        ));
                    }
                }
            }
            return None;
        }

        let project_write_block = self.project_write_block();
        if let Some(dialog) = &mut self.projects_dialog {
            match dialog.handle_key(key, project_write_block) {
                DialogResult::Continue => {}
                DialogResult::Cancel | DialogResult::Submit(()) => {
                    self.projects_dialog = None;
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.plugin_manager_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel | DialogResult::Submit(()) => {
                    self.plugin_manager_dialog = None;
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.skills_manager_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel | DialogResult::Submit(()) => {
                    self.skills_manager_dialog = None;
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.group_picker_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.group_picker_dialog = None;
                }
                DialogResult::Submit(Pick::Option(mode)) => {
                    self.group_picker_dialog = None;
                    if mode != self.group_by {
                        self.apply_group_by(mode);
                    }
                }
                DialogResult::Submit(Pick::Action) => {
                    self.group_picker_dialog = None;
                    self.open_new_group_dialog();
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.project_session_picker_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.project_session_picker_dialog = None;
                }
                DialogResult::Submit(path) => {
                    self.project_session_picker_dialog = None;
                    self.open_new_session_dialog();
                    if let Some(d) = &mut self.new_dialog {
                        d.set_path(path);
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.attach_project_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.attach_project_dialog = None;
                }
                DialogResult::Submit(project) => {
                    let id = dialog.session_id().to_string();
                    self.attach_project_dialog = None;
                    self.finish_add_project(&id, &project);
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.sort_picker_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                // The sort picker has no action entry.
                DialogResult::Cancel | DialogResult::Submit(Pick::Action) => {
                    self.sort_picker_dialog = None;
                }
                DialogResult::Submit(Pick::Option(order)) => {
                    self.sort_picker_dialog = None;
                    self.apply_sort_order(order);
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.profile_picker_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.profile_picker_dialog = None;
                }
                DialogResult::Submit(action) => match action {
                    ProfilePickerAction::Switch(name) => {
                        self.profile_picker_dialog = None;
                        // The synthetic "all" entry (only present in filtered mode)
                        // switches back to all-profiles mode
                        let profile = if self.active_profile.is_some() && name == "all" {
                            None
                        } else {
                            Some(name)
                        };
                        if profile
                            .as_deref()
                            .is_some_and(|name| self.session_feed.applied_profile_missing(name))
                        {
                            self.show_profile_picker();
                            return None;
                        }
                        if let Err(e) = self.switch_profile(profile) {
                            tracing::error!(target: "tui.input", "Failed to switch profile: {}", e);
                        }
                    }
                    ProfilePickerAction::Created(name) => {
                        let result = self.submit_namespace_intent(
                            crate::daemon::NamespaceMutation::Profile(
                                crate::daemon::ProfileMutation::Create(
                                    crate::daemon::CreateProfileBody { name: name.clone() },
                                ),
                            ),
                            NamespaceIntent::ProfileCreated(name),
                        );
                        match result {
                            Ok(()) => self.profile_picker_dialog = None,
                            Err(error) => {
                                self.info_dialog = Some(InfoDialog::new(
                                    "Could Not Create Profile",
                                    &error.to_string(),
                                ))
                            }
                        }
                    }
                    ProfilePickerAction::Deleted(name) => {
                        let result = self.submit_namespace_intent(
                            crate::daemon::NamespaceMutation::Profile(
                                crate::daemon::ProfileMutation::Delete {
                                    name: name.clone(),
                                    query: Default::default(),
                                },
                            ),
                            NamespaceIntent::ProfileDeleted(name),
                        );
                        match result {
                            Ok(()) => self.profile_picker_dialog = None,
                            Err(error) => {
                                self.info_dialog = Some(InfoDialog::new(
                                    "Could Not Delete Profile",
                                    &error.to_string(),
                                ))
                            }
                        }
                    }
                },
            }
            return None;
        }

        // Send message dialog
        if let Some(dialog) = &mut self.send_message_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.send_message_dialog = None;
                    self.pending_message = None;
                    self.pending_send_target = live_send::LiveSendTarget::Agent;
                }
                DialogResult::Submit(message) => {
                    self.send_message_dialog = None;
                    if let Some(intent) = self.pending_message.take() {
                        return Some(match intent {
                            MessageIntent::Send(id) => Action::SendMessage(id, message),
                            MessageIntent::RetryExisting { id, expected } => {
                                if self.operation_retry_expected(&id) != Some(expected.as_str()) {
                                    self.keep_operation_retry_draft(
                                        id,
                                        message,
                                        "The recovery selection changed.",
                                    );
                                    return None;
                                }
                                Action::RetryOperation(crate::tui::app::OperationRetryIntent {
                                    session_id: id,
                                    text: message,
                                    expected,
                                })
                            }
                        });
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.agent_question_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.agent_question_dialog = None;
                    self.pending_permission_response = None;
                }
                DialogResult::Submit(answers) => {
                    self.agent_question_dialog = None;
                    if let Some(PermissionResponseTarget::Integration {
                        session_id,
                        snapshot,
                    }) = self.pending_permission_response.take()
                    {
                        let response =
                            aoe_plugin_api::agent_integration::AgentIntegrationResponse::Question {
                                answers,
                            };
                        if let Some(instance) = self.get_instance(&session_id) {
                            if let Err(error) = crate::plugin::agent_integration::respond(
                                instance, &snapshot, response,
                            ) {
                                self.info_dialog = Some(reply_error_dialog(&error));
                            }
                        } else {
                            self.info_dialog = Some(InfoDialog::new(
                                "Response Not Sent",
                                "The session is no longer available. The response was not sent.",
                            ));
                        }
                    }
                }
            }
            return None;
        }

        // Permission response dialog
        if let Some(dialog) = &mut self.permission_response_dialog {
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.permission_response_dialog = None;
                    self.pending_permission_response = None;
                }
                DialogResult::Submit(choice) => {
                    self.permission_response_dialog = None;
                    if let Some(target) = self.pending_permission_response.take() {
                        match target {
                            PermissionResponseTarget::Terminal(session_id) => {
                                self.execute_permission_response(&session_id, choice);
                            }
                            PermissionResponseTarget::Declared { session_id, agent } => {
                                self.execute_declared_permission_response(
                                    &session_id,
                                    choice,
                                    &agent,
                                );
                            }
                            PermissionResponseTarget::Structured { session_id, nonce } => {
                                self.resolve_structured_approval(session_id, nonce, choice);
                            }
                            PermissionResponseTarget::Integration {
                                session_id,
                                snapshot,
                            } => {
                                if self.get_instance(&session_id).is_none() {
                                    self.info_dialog = Some(InfoDialog::new(
                                        "Response Not Sent",
                                        "The session is no longer available. The response was not sent.",
                                    ));
                                    return None;
                                }
                                let Some(prompt) = snapshot.prompt.as_ref() else {
                                    self.info_dialog = Some(InfoDialog::new(
                                        "Response Not Sent",
                                        "The provider no longer has a pending prompt. The response was not sent.",
                                    ));
                                    return None;
                                };
                                // The Daemon owns the reply: it publishes this prompt under a
                                // nonce and writes the plugin's reply file itself, so the
                                // snapshot only had to draw the dialog.
                                let nonce = crate::plugin::agent_integration::prompt_nonce(
                                    &snapshot, prompt,
                                );
                                self.resolve_structured_approval(session_id, nonce, choice);
                            }
                        }
                    }
                }
            }
            return None;
        }

        if let Some(dialog) = &mut self.update_confirm_dialog {
            use crate::tui::dialogs::DialogResult;
            match dialog.handle_key(key) {
                DialogResult::Continue => {}
                DialogResult::Cancel => {
                    self.update_confirm_dialog = None;
                }
                DialogResult::Submit(()) => {
                    let method = dialog.method.clone();
                    let version = dialog.latest_version.clone();
                    self.update_confirm_dialog = None;
                    return Some(Action::SpawnUpdate(method, version));
                }
            }
            return None;
        }

        // Ctrl+L toggles the last-prompt footer. Routed here, after the live-send
        // relay and every dialog above, and gated on `!is_live_send_capturing()`
        // with exact modifiers, so a configured `C-l` exit/leader still reaches
        // the agent and a distinct Ctrl+Alt+L is not consumed.
        if key.code == KeyCode::Char('l')
            && key.modifiers == KeyModifiers::CONTROL
            && !self.is_live_send_capturing()
        {
            self.show_last_prompt = !self.show_last_prompt;
            if !self.show_last_prompt {
                self.last_prompt_cache = None;
            }
            return None;
        }

        // Drain a queued earned-tip pop now that the home view is idle: every
        // overlay-routing block above has returned. Skipped while searching so it can't
        // interrupt a query, and opening it consumes the keystroke. #2262
        if !self.search_active
            && self
                .pending_tip_pop
                .is_some_and(|tip| tip.id != crate::tips::SHORTCUT_BAR_TIP_ID)
            && self.drain_pending_tip_pop()
        {
            return None;
        }

        // Search mode takes priority over the Ctrl+K palette binding below: while the
        // search input is focused every key feeds the box, and Esc exits first. Moving
        // this past the Ctrl+K check would let palette activation clobber search input.
        if self.search_active {
            match key.code {
                KeyCode::Esc => {
                    self.search_active = false;
                    self.search_query = Input::default();
                    self.search_matches.clear();
                    self.search_match_index = 0;
                }
                KeyCode::Enter => {
                    // vim-parity: Enter commits but keeps `search_matches` and
                    // `search_query` so `n`/`N` survive reloads
                    // (`refresh_search_matches` re-scores the same query). Esc above is
                    // the cancel-and-clear path. See #2676.
                    self.search_active = false;
                }
                _ => {
                    self.search_query
                        .handle_event(&crossterm::event::Event::Key(key));
                    self.update_search();
                }
            }
            return None;
        }

        // Strict-mode relocation happens inside dispatch_action_key through the shared
        // bindings registry, so no key rewriting happens here.
        self.dispatch_action_key(key, update_info)
    }

    /// Whether the bottom search bar renders: while typing, or while a committed query
    /// is still set, so a zero-result `/xyzzy` keeps showing `/xyzzy [0/0]` instead of
    /// vanishing. Gated on the query rather than `search_matches`, and every search-exit
    /// path clears `search_query`. Reserves a list row in both states so the bar never
    /// overlaps the last session row.
    pub(super) fn search_bar_visible(&self) -> bool {
        self.search_active || !self.search_query.value().is_empty()
    }

    /// Run the main action dispatch on a key.
    ///
    /// Extracted from `handle_key` so the command palette routes through the same path.
    /// Relocatable action keys resolve through the shared [`bindings`](super::bindings)
    /// registry, so the dispatcher, palette and help overlay cannot drift on which chord
    /// an action binds to. Pure navigation keys, which never relocate, stay as explicit
    /// arms tried after the registry, and the strict-mode typing guard is the fallback.
    fn dispatch_action_key(
        &mut self,
        key: KeyEvent,
        update_info: Option<&crate::update::UpdateInfo>,
    ) -> Option<Action> {
        // Dynamic tool session hotkeys (checked before everything else).
        if let Some(tool_name) = self.match_tool_hotkey(&key) {
            return self.activate_tool(tool_name, true);
        }

        // Context-dependent Esc handling (not a relocatable action).
        match key.code {
            // Esc clears a committed search (the input box is already closed). Gated on
            // the query, not `search_matches`, so a zero-result committed search is still
            // dismissable rather than stuck on screen.
            KeyCode::Esc if !self.search_query.value().is_empty() => {
                self.search_matches.clear();
                self.search_match_index = 0;
                self.search_query = Input::default();
                return None;
            }
            KeyCode::Esc if matches!(self.view_mode, ViewMode::Tool(_)) => {
                self.cancel_native_attachment();
                self.view_mode = ViewMode::Structured;
                return None;
            }
            _ => {}
        }

        // Registry-driven action keys.
        let ctx = self.bindings_ctx(false);
        if let Some(id) = bindings::resolve(&key, self.strict_hotkeys, &ctx) {
            return self.run_action(id, update_info);
        }
        if let Some(fqid) = self.plugin_command_for_key(&key) {
            return self.run_plugin_command_from_keybind(&fqid);
        }

        // Navigation / structural keys: identical in both modes, never relocate.
        match key.code {
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => self.move_cursor(-10),
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => self.move_cursor(10),
            KeyCode::Char('{') => self.move_cursor(-10),
            KeyCode::Char('}') => self.move_cursor(10),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::Home => {
                self.cursor = 0;
                self.mouse_pos = None;
                self.update_selected();
            }
            KeyCode::End | KeyCode::Char('G') if !self.flat_items.is_empty() => {
                self.cursor = self.flat_items.len() - 1;
                self.mouse_pos = None;
                self.update_selected();
            }
            // `<` and `>` move the divider in their on-screen direction.
            KeyCode::Char('<') => match self.sidebar_position {
                SidebarPosition::Left => self.shrink_list(),
                SidebarPosition::Right => self.grow_list(),
            },
            KeyCode::Char('>') => match self.sidebar_position {
                SidebarPosition::Left => self.grow_list(),
                SidebarPosition::Right => self.shrink_list(),
            },
            KeyCode::Left | KeyCode::Char('h') => self.collapse_group_at_cursor(),
            // Only Right enters the suggestions pane: with `l` too, `h` looked like the
            // way back out but toggles the row instead. Tab and Enter also enter.
            KeyCode::Right | KeyCode::Char('l') => {
                if key.code == KeyCode::Right && self.focus_suggestions_pane() {
                    return None;
                }
                if let Some(Item::Group {
                    path, collapsed, ..
                }) = self.flat_items.get(self.cursor)
                {
                    if *collapsed {
                        let path = path.clone();
                        self.toggle_group_collapsed(&path);
                    }
                }
            }
            // After the registry, so a user binding on `+` or `-` still wins. Only a
            // question on screen takes an answer.
            KeyCode::Char(c @ ('+' | '-'))
                if !self.home_ask_targets.is_empty()
                    && !self.home_takes_char(c)
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.answer_home_ask(c == '+');
            }
            // After the registry, so a user binding on `.` still wins. Only a line on
            // screen takes the key.
            KeyCode::Char('.')
                if self.setting_notice_dismiss.is_some()
                    && !self.home_takes_char('.')
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.dismiss_setting_notice();
            }
            // Strict-mode typing guard: a bare lowercase letter bound to nothing opens
            // the compose dialog pre-filled with that character (the
            // no-destructive-lowercase contract).
            KeyCode::Char(c)
                if self.strict_hotkeys
                    && key.modifiers == KeyModifiers::NONE
                    && c.is_ascii_lowercase() =>
            {
                self.capture_letter_to_compose(c);
            }
            _ => {}
        }
        None
    }

    pub(super) fn drain_pending_diff_override(&mut self) {
        let Some((id, branch)) = self
            .diff_view
            .as_mut()
            .and_then(DiffView::take_pending_override)
        else {
            return;
        };
        if self.get_instance(&id).is_some_and(|inst| inst.is_trashed())
            || self
                .session_feed
                .applied_session(&id)
                .is_some_and(|row| row.trashed_at.is_some())
        {
            self.diff_view = None;
            return;
        }
        let Some(diff) = self.diff_view.as_ref() else {
            return;
        };
        if diff.base_save.is_some() {
            self.diff_view.as_mut().unwrap().base_not_saved(
                "A base save is already pending; this comparison is not submitted.",
            );
            return;
        }
        let matches = self
            .session_feed
            .applied_session(&id)
            .is_some_and(|row| row.profile == diff.profile);
        let epoch = self.session_feed.applied_epoch().map(str::to_owned);
        let result = if matches {
            self.session_feed.submit_diff_base(id, branch.clone())
        } else {
            Err(anyhow::anyhow!(
                "The original session/profile is not in the applied runtime; no change submitted"
            ))
        };
        let diff = self.diff_view.as_mut().unwrap();
        match result {
            Ok(receiver) => {
                diff.base_save_epoch = epoch;
                diff.base_save_branch = branch;
                diff.base_save = Some(receiver);
            }
            Err(error) => diff.base_not_saved(&error.to_string()),
        }
    }
    fn submit_snooze_duration(&mut self, minutes: u32) {
        let result = match self.pending_snooze_session.clone() {
            Some(id) if self.get_instance(&id).is_some() => self.snooze_session_for(&id, minutes),
            _ => Err(anyhow::anyhow!(
                "The original snooze target is unavailable; no change submitted"
            )),
        };
        match result {
            Ok(()) => {
                self.snooze_duration_dialog = None;
                self.pending_snooze_session = None;
            }
            Err(error) => {
                if let Some(dialog) = &mut self.snooze_duration_dialog {
                    dialog.reject(minutes, &error.to_string());
                }
            }
        }
    }

    /// Execute a resolved [`ActionId`], the single home for each action's behavior, so
    /// the keyboard dispatcher and the command palette cannot diverge.
    pub(super) fn run_action(
        &mut self,
        id: ActionId,
        update_info: Option<&crate::update::UpdateInfo>,
    ) -> Option<Action> {
        // A row still being created has no runtime to command yet. The
        // keyboard dispatcher and the command palette both route here, so they
        // cannot diverge on what an action does.
        if id.needs_canonical_session() && self.is_creating_stub_selected() {
            self.flash_status("Still creating this session; it has no runtime yet");
            return None;
        }
        if self.selected_is_trashed()
            && !matches!(
                id,
                ActionId::Quit
                    | ActionId::Help
                    | ActionId::ResolveIndeterminate
                    | ActionId::SearchStart
                    | ActionId::SearchNext
                    | ActionId::NewSession
                    | ActionId::NewFromProject
                    | ActionId::Serve
                    | ActionId::Settings
                    | ActionId::Profiles
                    | ActionId::Projects
                    | ActionId::Plugins
                    | ActionId::Skills
                    | ActionId::SandboxLogin
                    | ActionId::McpLogin
                    | ActionId::Update
                    | ActionId::ToggleArchive
                    | ActionId::Delete
                    | ActionId::TogglePreviewInfo
                    | ActionId::ToggleHideStopped
                    | ActionId::ToggleNeedsYou
                    | ActionId::SessionFilter
                    | ActionId::ClearSessionFilter
                    | ActionId::ToggleDiagnostics
                    | ActionId::OpenSystemHealth
                    | ActionId::SortPicker
                    | ActionId::GroupBy
                    | ActionId::Tips
                    | ActionId::EmptyTrash
                    | ActionId::RestoreTrash
                    | ActionId::RetryTrash
                    | ActionId::OpenCommandPalette
                    | ActionId::PreviewScrollUp
                    | ActionId::PreviewScrollDown
                    | ActionId::DismissUpdateBanner
                    | ActionId::CancelImagePull
                    | ActionId::Activate
            )
        {
            return None;
        }
        if let Some(feature) = id.feature_use() {
            crate::tui::telemetry::report_feature_use(feature);
        }
        match id {
            ActionId::Quit => return Some(Action::Quit),
            ActionId::Activate => {
                if self.focus_suggestions_pane() || self.activate_plugin_page(PageIntent::Live) {
                    return None;
                }
                if self.selected_session.is_some() {
                    return self.activate_selected_session();
                } else if let Some(Item::Group { path, .. }) = self.flat_items.get(self.cursor) {
                    let path = path.clone();
                    self.toggle_group_collapsed(&path);
                }
            }
            ActionId::ActivateAlt => {
                if self.focus_suggestions_pane() || self.activate_plugin_page(PageIntent::Attach) {
                    return None;
                }
                // A structured view has no pane to attach, so the press opens it the way
                // `Activate` does, which also dismisses System Health over its composer.
                if self
                    .selected_session
                    .as_deref()
                    .is_some_and(|id| self.structured_view_selected(id))
                {
                    return self.activate_selected_session();
                }
                return self.tab_attach_action();
            }
            ActionId::ResolveIndeterminate => {
                if self.pending_indeterminate_queue.is_empty()
                    && !self.session_feed.namespace_indeterminate()
                {
                    self.flash_status("No unknown runtime changes to resolve");
                } else {
                    self.promote_next_indeterminate();
                }
            }
            ActionId::Help => {
                self.show_help = true;
                self.help_scroll = 0;
            }
            ActionId::ToolPicker => {
                if matches!(self.view_mode, ViewMode::Tool(_)) {
                    self.cancel_native_attachment();
                    self.view_mode = ViewMode::Structured;
                } else if self.has_tool_targets() {
                    self.open_tool_picker();
                }
            }
            ActionId::SearchStart => {
                self.search_active = true;
                self.search_query = Input::default();
                // Committed matches from a prior `/`-search persist across `Enter`
                // (#2676); clear them here so `[i/N]` doesn't render over an empty input
                // on reopen.
                self.search_matches.clear();
                self.search_match_index = 0;
            }
            ActionId::SearchNext => {
                if self.search_matches.is_empty() {
                    return None;
                }
                self.search_match_index = (self.search_match_index + 1) % self.search_matches.len();
                self.cursor = self.search_matches[self.search_match_index];
                self.update_selected();
            }
            ActionId::NewSession => self.open_new_session_dialog(),
            ActionId::NewFromSelection => self.open_new_from_selection(),
            ActionId::NewFromProject => self.open_project_session_picker(),
            ActionId::AttachTerminal => return self.attach_terminal_for_selected(),
            ActionId::ToggleView => {
                // Same contract as the terminal-mode and profile switches: a
                // pending native preparation is bound to the mode it was
                // prepared for.
                self.cancel_native_attachment();
                self.view_mode = match self.view_mode {
                    ViewMode::Structured => ViewMode::Terminal,
                    ViewMode::Terminal | ViewMode::Tool(_) => ViewMode::Structured,
                };
            }
            ActionId::SendMessage => {
                // Only Structured view on screen has no compose target. In the
                // paired Terminal view `m` composes that terminal, the pane shown.
                if let Some(id) = self
                    .selected_structured_session()
                    .filter(|id| self.structured_view_selected(id))
                {
                    // Entry is refused: keep buffered paste in the home buffer so
                    // it stays visible instead of draining into a view that won't open.
                    self.exit_live_send_if_active();
                    return Some(Action::OpenStructuredView(id));
                }
                self.open_send_message_dialog()
            }
            ActionId::RespondToPermission => self.open_permission_response_dialog(),
            ActionId::Stop => self.stop_selected(),
            ActionId::Delete => self.open_delete_for_selected(),
            ActionId::Rename => self.open_rename_for_selected(),
            ActionId::SetWorktreeName => self.open_worktree_name_for_selected(),
            ActionId::AddProject => self.open_add_project_for_selected(),
            ActionId::Diff => self.open_diff_for_selected(),
            ActionId::Serve => self.open_connections(),
            ActionId::Settings => self.open_settings(),
            ActionId::Suggestions => self.focus_suggestions(),
            ActionId::Profiles => self.show_profile_picker(),
            ActionId::Projects => {
                let profile = self.config_profile();
                self.projects_dialog =
                    Some(ProjectsDialog::new(&profile).with_tools(&self.dialog_tools()));
            }
            ActionId::Plugins => {
                self.plugin_manager_dialog = Some(crate::tui::dialogs::PluginManagerDialog::new());
            }
            ActionId::Skills => {
                self.skills_manager_dialog = Some(crate::tui::dialogs::SkillsManagerDialog::new());
            }
            ActionId::SandboxLogin => self.open_sandbox_login(),
            ActionId::McpLogin => {
                self.mcp_login_dialog = Some(crate::tui::dialogs::McpLoginDialog::open(
                    self.active_profile.clone(),
                ));
            }
            ActionId::Restart => self.open_restart_dialog(),
            ActionId::Update => return self.run_update(update_info),
            ActionId::ToggleArchive => {
                if self.selected_group.is_some() {
                    self.prompt_archive_selected_group();
                } else if let Err(e) = self.toggle_archive_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Archive not changed", &e.to_string()));
                }
            }
            id @ (ActionId::MoveRowUp | ActionId::MoveRowDown) => {
                let delta = if id == ActionId::MoveRowUp { -1 } else { 1 };
                if let Err(e) = self.move_row_at_cursor(delta) {
                    self.info_dialog = Some(InfoDialog::new("Order not changed", &e.to_string()));
                }
            }
            ActionId::TogglePin => {
                if let Err(e) = self.toggle_pin_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Pin not changed", &e.to_string()));
                }
            }
            // Snooze shares non-strict `h` with the vim-style collapse, which a header keeps.
            ActionId::ToggleSnooze
                if matches!(self.flat_items.get(self.cursor), Some(Item::Group { .. })) =>
            {
                self.collapse_group_at_cursor();
            }
            ActionId::ToggleSnooze => {
                if let Err(e) = self.toggle_snooze_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Snooze not changed", &e.to_string()));
                }
            }
            ActionId::ToggleHidden => match self.hide_target_at_cursor() {
                Some(target) => self.change_hidden(target),
                None => self.flash_status("Only sessions and groups can be hidden"),
            },
            ActionId::ToggleUnread => {
                if let Err(e) = self.toggle_unread_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Unread not changed", &e.to_string()));
                }
            }
            ActionId::ToggleContainer => self.toggle_container_for_selected(),
            ActionId::TogglePreviewInfo => self.toggle_preview_info(),
            ActionId::ToggleSplitTerminal => self.toggle_split_terminal(),
            ActionId::ToggleHideStopped => self.toggle_hide_stopped_in_groups(),
            ActionId::ToggleNeedsYou => self.toggle_needs_you_only(),
            ActionId::SessionFilter => self.open_session_filter(),
            ActionId::ClearSessionFilter => self.clear_session_filter(),
            ActionId::ToggleDiagnostics => self.toggle_diagnostics(),
            ActionId::OpenSystemHealth => self.open_system_health(),
            ActionId::SortPicker => self.show_sort_picker(),
            ActionId::GroupBy => self.show_group_picker(),
            ActionId::ToggleProjectPin => self.toggle_project_pin_at_cursor(),
            ActionId::Tips => self.open_tips_dialog(),
            ActionId::Fork => self.open_fork_from_selection(),
            ActionId::EmptyTrash => self.prompt_empty_trash(),
            ActionId::UndoOrderChange => {
                if let Err(e) = self.undo_order_change() {
                    self.info_dialog = Some(InfoDialog::new("Order not restored", &e.to_string()));
                }
            }
            ActionId::RestoreTrash => self.restore_selected_from_trash(),
            ActionId::RetryTrash => self.retry_selected_trash(),
            ActionId::AutoName => return self.auto_name_selected(),
            ActionId::OpenCommandPalette => self.open_command_palette(),
            ActionId::PreviewScrollUp => {
                if self.selected_is_trashed() {
                    self.scroll_preview_offset(i32::from(PAGE_STEP));
                } else {
                    self.preview_click_seed = None;
                    self.seed_preview_scroll_from_view();
                    self.preview_scroll_offset =
                        self.preview_scroll_offset.saturating_add(PAGE_STEP);
                    self.preview_explicit_tail = false;
                }
            }
            ActionId::PreviewScrollDown => {
                if self.selected_is_trashed() {
                    self.scroll_preview_offset(-i32::from(PAGE_STEP));
                } else {
                    self.preview_click_seed = None;
                    self.seed_preview_scroll_from_view();
                    self.preview_scroll_offset =
                        self.preview_scroll_offset.saturating_sub(PAGE_STEP);
                    self.preview_explicit_tail = self.preview_scroll_offset == 0;
                }
            }
            // `App` handles these chords before the home view sees them.
            ActionId::DismissUpdateBanner | ActionId::CancelImagePull => {}
        }
        None
    }

    fn open_new_from_selection(&mut self) {
        if self.pick_profile_if_missing() {
            return;
        }
        if self.creating_stub_id.is_some() {
            self.info_dialog = Some(InfoDialog::new(
                "Please Wait",
                "A session is already being created. Wait for it to finish or press Ctrl+C to cancel.",
            ));
            return;
        }
        // Same gate as `open_new_session_dialog`: with no agent available the dialog has
        // nothing to create, so point at setup instead. Keeps `'N'` and the group menu's
        // New Session in step with `'n'` and the empty-sidebar menu.
        let tools = self.dialog_tools();
        if !tools.any_in_profiles() {
            self.show_no_agents();
            return;
        }
        let prefill_path = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .map(|inst| inst.repo_path().to_string())
            .or_else(|| {
                // No session selected (a project/group right-click, or `'N'` on a
                // header): borrow a member's repo path so the new session lands in the
                // same project, matching the web sidebar's per-project "+".
                self.selected_group
                    .as_ref()
                    .and_then(|g| self.group_repo_path(g))
            });
        let prefill_group = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .and_then(|inst| {
                if inst.group_path.is_empty() {
                    None
                } else {
                    Some(inst.group_path.clone())
                }
            })
            .or_else(|| {
                // A Repository header is not a Group; a Group nested under one prefills
                // only its own path.
                if self.group_by == GroupByMode::Project {
                    return self
                        .selected_group
                        .as_deref()
                        .and_then(|g| super::rows::split_project_view_path(g).1)
                        .map(str::to_string);
                }
                // The scratch bucket's group_path is an internal sentinel; show
                // its display label in the Group field, not the raw sentinel (#3237).
                self.selected_group
                    .as_deref()
                    .map(|g| crate::session::project_group_display_name(g).to_string())
            });

        if prefill_path.is_some() || prefill_group.is_some() || self.selected_group.is_some() {
            let existing_groups: Vec<String> = self.all_group_paths();
            let current_profile = self
                .profile_for_cursor(self.cursor)
                .unwrap_or_else(|| self.config_profile());
            let profiles =
                list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
            let mut dialog =
                NewSessionDialog::new(tools, existing_groups, &current_profile, profiles);
            dialog.set_recent_sessions(self.instances());
            // With the path known, the user lands on naming the session.
            if let Some(path) = prefill_path {
                dialog.set_path(path);
                dialog.focus_title();
            }
            if let Some(group) = prefill_group {
                dialog.set_group(group);
            }
            // After the path: setting it re-resolves the defaults these replace.
            if let Some(inst) = self
                .selected_session
                .as_ref()
                .and_then(|id| self.get_instance(id))
            {
                dialog.inherit_session(inst);
            }
            self.new_dialog = Some(dialog);
            // The user just used N, so they've discovered it; suppress the tip
            // that teaches it.
            self.record_used_new_from_selection();
        }
    }

    /// Whether the session `id` can be forked, so the context menu shows "Fork session"
    /// only when the palette action would succeed: a structured parent needs an agent
    /// advertising the ACP fork capability, which in a sandbox must also name its conversation
    /// file, and a terminal parent a forkable terminal agent.
    /// The captured-conversation precondition is deliberately not checked, so the row
    /// still shows for a not-yet-started session and the action explains "nothing to fork
    /// yet", as other rows do.
    pub(super) fn session_can_fork(&self, id: &str) -> bool {
        let Some(inst) = self.get_instance(id) else {
            return false;
        };
        if inst.is_structured() {
            crate::session::fork::structured_fork_capable_in(
                &inst.source_profile,
                inst.repo_config_path(),
                &inst.tool,
                inst.agent_name.as_deref(),
            ) && (!inst.is_sandboxed()
                || crate::session::fork::sandbox_fork_refusal_in(
                    &inst.source_profile,
                    inst.repo_config_path(),
                    &inst.tool,
                    inst.agent_name.as_deref(),
                )
                .is_none())
        } else {
            crate::session::fork::terminal_session_can_fork(inst)
        }
    }

    /// Whether the session's persisted view can be switched, and which it renders now:
    /// `Some(is_structured)` when the context menu should offer a switch. A structured
    /// session can go back to a terminal only when opening it could offer that switch;
    /// a terminal one can go structured only when its tool is ACP-capable and
    /// `acp.structured_view` is not `off`, the same gate as the new-session toggle.
    /// Archived, trashed and mid-lifecycle rows are excluded: their agent is deliberately
    /// stopped and the swap would boot a worker behind the parked state.
    pub(super) fn session_switch_view_target(&self, id: &str) -> Option<bool> {
        let inst = self.get_instance(id)?;
        if inst.is_archived()
            || inst.is_trashed()
            || matches!(inst.status, Status::Creating | Status::Deleting)
        {
            return None;
        }
        if inst.is_structured() {
            return (self.worker_open(id) == WorkerOpen::Switch).then_some(true);
        }
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &inst.source_profile,
            inst.repo_config_path(),
        );
        // The reverse direction stays available regardless, so a session can always get out.
        (config.acp.structured_view.is_offered()
            && crate::session::builder::structured::tool_acp_capable(&inst.tool, &config))
        .then_some(false)
    }

    /// Confirm before flipping the selected session's view. A switch to terminal
    /// returns the action that runs the Daemon preflight Enter also runs.
    pub(super) fn prompt_switch_view_for_selected(&mut self) -> Option<Action> {
        let id = self.selected_session.clone()?;
        self.prompt_switch_view_for_session(&id)
    }

    /// How opening worker Session `id` in the TUI behaves. The TUI has no
    /// terminal surface for it, so only a Session whose agent resolves a
    /// terminal command can be switched. A fork still being prepared is held:
    /// a switch there plans no conversation, which drops the forked one. A
    /// fork that failed or stopped stays pending too, and offers a restart.
    /// Rows mid-lifecycle and Daemons that refuse writes offer nothing.
    pub(in crate::tui) fn worker_open(&self, id: &str) -> WorkerOpen {
        let Some(inst) = self.get_instance(id) else {
            return WorkerOpen::WebOnly;
        };
        if inst.is_archived() {
            return WorkerOpen::Archived;
        }
        if matches!(inst.status, Status::Creating | Status::Deleting) {
            return WorkerOpen::InTransition;
        }
        if self.session_feed.daemon_read_only() || self.session_feed.cityhall_mode() {
            return WorkerOpen::ReadOnly;
        }
        if inst.fork_pending.is_some() && inst.acp_session_id.is_none() {
            return if matches!(inst.status, Status::Error | Status::Stopped) {
                WorkerOpen::ForkFailed
            } else {
                WorkerOpen::ForkPending
            };
        }
        if self.terminal_resolves_for(inst) {
            WorkerOpen::Switch
        } else {
            WorkerOpen::WebOnly
        }
    }

    /// Whether the Session's agent resolves a terminal command, cached per
    /// Session because the footer asks on every redraw and a plugin-declared
    /// tool resolves repo config from disk.
    fn terminal_resolves_for(&self, inst: &Instance) -> bool {
        let key = TerminalResolveKey {
            tool: inst.tool.clone(),
            command: inst.command.clone(),
            agent_name: inst.agent_name.clone(),
            terminal_rebind_pending: inst.terminal_rebind_pending,
            profile: inst.effective_profile(),
            repo_path: inst.repo_config_path().to_path_buf(),
        };
        if let Some((cached, resolves)) = self.worker_resolve_cache.borrow().get(&inst.id) {
            if *cached == key {
                return *resolves;
            }
        }
        let resolves = if inst.terminal_rebind_pending {
            inst.terminal_switch_resolves_command(&inst.effective_acp_agent())
        } else {
            inst.terminal_launch_resolves_command()
        };
        self.worker_resolve_cache
            .borrow_mut()
            .insert(inst.id.clone(), (key, resolves));
        resolves
    }

    /// How the TUI names the way to a Structured conversation it cannot open:
    /// the Web dashboard when this build and plugin can open it, otherwise the
    /// existing CLI attach route.
    pub(in crate::tui) fn structured_open_hint(&self, session_id: &str) -> String {
        structured_open_hint_for(
            session_id,
            dashboard_available(),
            &self.key_label(ActionId::Serve),
        )
    }

    /// Confirm before flipping `id`'s view: enabling structured view destroys the
    /// tmux scrollback, and disabling destroys the ACP transcript unless the
    /// pairing is CLI-resumable, where the conversation continues via `--resume`
    /// and the copy says so (#2252). The id is stashed because `ConfirmDialog`
    /// carries only an action string. Returns false when the row cannot switch.
    fn prompt_switch_view_for_session(&mut self, id: &str) -> Option<Action> {
        let is_structured = self.session_switch_view_target(id)?;
        if is_structured {
            // The Daemon's plan decides the conversation choice and whether the
            // switch is blocked; a local dialog would submit an empty request the
            // Daemon refuses for an unbound or unverifiable history.
            return Some(Action::OpenStructuredView(id.to_string()));
        }
        // Mirrors the backend gate (agents::acp_transcript_cli_resumable). See #2252.
        let keeps_context = self.get_instance(id).is_some_and(|inst| {
            let registry = crate::acp::AgentRegistry::with_defaults();
            inst.acp_transcript_cli_resumable(&registry, &inst.effective_acp_agent())
        });
        let body = if keeps_context {
            "Switch this session to the structured view? The tmux pane and its \
             scrollback are cleared, but the conversation continues in structured \
             view when it has a saved transcript, otherwise it starts fresh; the \
             agent restarts under the aoe serve daemon (a local one is started if \
             none is running)."
                .to_string()
        } else {
            "Switch this session to the structured view? The tmux pane and its \
             scrollback are destroyed; the agent restarts under the aoe serve \
             daemon (a local one is started if none is running) with a fresh \
             conversation."
                .to_string()
        };
        self.pending_switch_view_session = Some(super::PendingViewSwitch {
            session_id: id.to_string(),
            to_structured: true,
            terminal_request: None,
        });
        self.confirm_dialog = Some(ConfirmDialog::new(
            "Switch to structured view",
            &body,
            "switch_view",
        ));
        None
    }

    /// The selected session's id when it is a previewable structured row: not mid
    /// create/delete and not parked in archive or trash, which render their own
    /// placeholders. Drives preview-on-select and the active-view liveness check.
    pub(in crate::tui) fn selected_structured_session(&self) -> Option<String> {
        let id = self.selected_session.clone()?;
        let inst = self.get_instance(&id)?;
        let previewable = inst.is_structured()
            && !matches!(inst.status, Status::Creating | Status::Deleting)
            && !inst.is_archived()
            && !inst.is_trashed();
        previewable.then_some(id)
    }

    /// Leave live-send mode if active, restoring pane sizing. The embedded structured
    /// view opens through this: both modes route keystrokes away from the home view and
    /// paint the preview pane, so they cannot coexist.
    pub(in crate::tui) fn exit_live_send_if_active(&mut self) {
        if let Some(state) = self.live_send.clone() {
            self.exit_live_send_and_restore_sizing(&state);
        }
    }

    /// Leave live mode, and drop an entry into it that is still being prepared: it would
    /// arrive after the click that left.
    pub(super) fn leave_live(&mut self) -> bool {
        let entering = self.entering_live();
        if entering {
            self.cancel_native_attachment();
        }
        let live = self.live_send.is_some();
        self.exit_live_send_if_active();
        live || entering
    }

    /// Whether a pane is being prepared for live mode.
    pub(super) fn entering_live(&self) -> bool {
        self.pending_native_attachment
            .as_ref()
            .is_some_and(|pending| {
                use super::panes::PaneIntent;
                matches!(
                    pending.intent,
                    PaneIntent::LiveSend(_) | PaneIntent::Focus(_)
                )
            })
            || self
                .pending_plugin_page
                .as_ref()
                .is_some_and(|pending| pending.intent != PageIntent::Attach)
    }

    /// A left press away from the live preview leaves live mode. The divider only resizes,
    /// and [`Self::handle_click`] decides for the rows.
    pub fn leave_live_on_click_away(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay()
            || self.preview_outer_area.contains(Position::from((col, row)))
            || self.hit_divider(col, row)
            || self.resolve_row_to_index(col, row).is_some()
        {
            return false;
        }
        self.leave_live()
    }

    /// Open the new-session dialog seeded as a fork of the selection: the fork resumes
    /// the parent's captured conversation under a fresh session id, inheriting its repo
    /// path and group like "new from selection". Refuses with an info dialog when the
    /// agent can't fork or nothing is captured yet.
    pub(super) fn open_fork_from_selection(&mut self) {
        if self.pick_profile_if_missing() {
            return;
        }
        if self.creating_stub_id.is_some() {
            self.info_dialog = Some(InfoDialog::new(
                "Please Wait",
                "A session is already being created. Wait for it to finish or press Ctrl+C to cancel.",
            ));
            return;
        }
        if !self.available_tools.any_in_profiles() {
            self.show_no_agents();
            return;
        }

        // Copy the parent fields into owned locals so the immutable borrow of `self` ends
        // before the mutable calls below.
        let Some(parent) = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
        else {
            return;
        };
        let tool = parent.tool.clone();
        let parent_ref = parent.fork_parent_ref().map_err(|error| error.to_string());
        let repo_path = if parent.is_structured() {
            parent.repo_path().to_string()
        } else {
            parent.project_path.clone()
        };
        let group_path = parent.group_path.clone();
        let title = parent.title.clone();
        let parent_is_structured = parent.is_structured();
        let parent_can_fork_structured = parent_is_structured
            && crate::session::fork::structured_fork_capable_in(
                &parent.source_profile,
                parent.repo_config_path(),
                &tool,
                parent.agent_name.as_deref(),
            );
        let parent_acp_session_id = parent.acp_session_id.clone();
        let parent_profile = parent.effective_profile();
        let parent_sandboxed = parent.is_sandboxed();
        let keeps_sandbox = parent_sandboxed
            && (parent_is_structured
                || crate::session::fork::named_conversation_execution(parent).is_some());
        let sandbox_refusal = (parent_is_structured && parent_sandboxed)
            .then(|| {
                crate::session::fork::sandbox_fork_refusal_in(
                    &parent.source_profile,
                    parent.repo_config_path(),
                    &tool,
                    parent.agent_name.as_deref(),
                )
            })
            .flatten();

        let seed = if parent_is_structured {
            // A structured parent forks via the ACP `session/fork` handshake rather than
            // the terminal resume-with-flag path, so the captured ACP session id is the
            // parent; without one there is nothing to fork.
            // Gated on the same predicate as the REST create-guard and the web
            // `acp_can_fork` projection: a resume-only ACP agent has no fork strategy, so
            // `session/fork` would be refused and silently downgrade to `session/new`,
            // handing back an empty session the user thinks is a fork.
            if !parent_can_fork_structured {
                self.info_dialog = Some(InfoDialog::new(
                        "Fork not supported",
                        &format!(
                            "The '{}' agent cannot fork a structured view session. Fork is available for agents that support the ACP fork capability, such as Claude.",
                            tool
                        ),
                    ));
                return;
            }
            if let Some(reason) = sandbox_refusal {
                self.info_dialog = Some(InfoDialog::new("Fork not supported", reason));
                return;
            }
            // Kept local to the structured path: an ACP parent never reaches
            // `terminal_fork_seed`, so no `ForkDenied` describes it. Named as
            // ACP so it cannot read as the terminal preallocated refusal.
            let Some(acp_id) = parent_acp_session_id.filter(|s| !s.is_empty()) else {
                self.info_dialog = Some(InfoDialog::new(
                    "Nothing to fork yet",
                    "This session has no captured ACP conversation to fork from. Send it at least one message first.",
                ));
                return;
            };
            crate::session::ForkSeed::Structured {
                parent_acp_session_id: acp_id,
                source_store: None,
            }
        } else {
            let child_id = crate::session::capture::generate_session_uuid();
            let seed = match parent_ref {
                Ok(parent_ref) => {
                    crate::session::fork::terminal_fork_seed(parent_ref, child_id, parent)
                }
                Err(error) => {
                    self.info_dialog = Some(InfoDialog::new("Fork not supported", &error));
                    return;
                }
            };
            match seed {
                Ok(s) => s,
                Err(denied) => {
                    let dialog_title = match denied {
                        crate::session::ForkDenied::AgentCannotFork { .. }
                        | crate::session::ForkDenied::ChildNotCapturable { .. }
                        | crate::session::ForkDenied::ForksOnlyInSandbox { .. }
                        | crate::session::ForkDenied::SandboxedParent { .. } => {
                            "Fork not supported"
                        }
                        crate::session::ForkDenied::NoParentSession
                        | crate::session::ForkDenied::UnlaunchedFork => "Nothing to fork yet",
                        crate::session::ForkDenied::UnqualifiedParent { .. } => {
                            "Conversation not qualified"
                        }
                    };
                    self.info_dialog = Some(InfoDialog::new(
                        dialog_title,
                        &denied.user_message(&title, &parent.id, &parent_profile),
                    ));
                    return;
                }
            }
        };

        let existing_groups: Vec<String> = self.all_group_paths();
        // A structured fork opens in its parent's profile, which the dialog then
        // keeps: a custom agent's command and store are the profile's.
        let current_profile = if parent_is_structured {
            parent_profile.clone()
        } else {
            self.profile_for_cursor(self.cursor)
                .unwrap_or_else(|| self.config_profile())
        };
        let profiles =
            list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
        let mut dialog = NewSessionDialog::new(
            self.available_tools.clone(),
            existing_groups,
            &current_profile,
            profiles,
        );
        dialog.set_recent_sessions(self.instances());
        dialog.set_path(repo_path);
        if !group_path.is_empty() {
            dialog.set_group(group_path);
        }
        dialog.set_title(format!("{} (fork)", title));
        // The seed forks the parent's agent, so the dialog opens on that agent rather
        // than the configured default; otherwise a Codex parent would land on claude.
        dialog.set_tool(&tool);
        dialog.set_fork_from(seed);
        if keeps_sandbox {
            dialog.keep_fork_sandboxed();
        }
        dialog.focus_title();
        self.new_dialog = Some(dialog);
    }

    /// A representative repo path for a selected group, so "New Session" can prefill the
    /// working directory. Project mode matches members by `project_group_key` (the label
    /// is a derived basename); manual mode by stored `group_path`, nested subgroups
    /// included. Org mode always returns `None`: an org spans many repos by design, as
    /// the web org header assumes. `None` too for an empty group, leaving the dialog on
    /// the default cwd, and for the synthetic scratch bucket, whose throwaway
    /// `<app_dir>/scratch/<id>` would tie a new session's cwd to another session's
    /// lifetime (#3237).
    pub(super) fn group_repo_path(&self, group_path: &str) -> Option<String> {
        if crate::session::is_synthetic_project_header(group_path) {
            return None;
        }
        let nested = format!("{group_path}/");
        let profile = self.selected_group_profile.as_deref();
        // Newest live member first, matching the rows the header is built from.
        self.instances
            .values()
            .filter(|inst| !inst.is_archived() && !inst.is_trashed())
            .filter(|inst| profile.is_none_or(|p| inst.source_profile == p))
            .filter(|inst| {
                let path = match self.group_by {
                    GroupByMode::Project => super::rows::project_view_path(inst),
                    GroupByMode::Group => inst.group_path.clone(),
                };
                path == group_path || path.starts_with(&nested)
            })
            .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
            .map(|inst| inst.repo_path().to_string())
            .or_else(|| {
                // An empty pinned project has no members to borrow from, so fall back to
                // the registered project's path; launching under it is the point of
                // pinning an empty project.
                if self.group_by == GroupByMode::Project {
                    self.registered_projects
                        .iter()
                        .find(|p| {
                            crate::session::projects::repo_label(&p.path)
                                == super::rows::split_project_view_path(group_path).0
                        })
                        .map(|p| p.path.clone())
                } else {
                    None
                }
            })
    }

    fn attach_terminal_for_selected(&mut self) -> Option<Action> {
        if self.selected_is_trashed() {
            return None;
        }
        // Quick-attach to paired terminal from any view.
        if let Some(id) = &self.selected_session {
            if let Some(inst) = self.get_instance(id) {
                if matches!(inst.status, Status::Deleting | Status::Creating) {
                    return None;
                }
            }
            let terminal_mode = if let Some(inst) = self.get_instance(id) {
                if inst.is_sandboxed() {
                    self.get_terminal_mode(id)
                } else {
                    TerminalMode::Host
                }
            } else {
                TerminalMode::Host
            };
            return Some(Action::AttachTerminal(id.clone(), terminal_mode));
        }
        None
    }

    pub(super) fn stop_selected(&mut self) {
        // Stop targets what the user is looking at: the paired terminal in Terminal view,
        // the tool session in Tool view. Only Agent view stops the agent session itself.
        match &self.view_mode {
            ViewMode::Terminal => {
                self.stop_terminal_selected();
                return;
            }
            ViewMode::Tool(tool_name) => {
                let tool_name = tool_name.clone();
                self.stop_tool_selected(&tool_name);
                return;
            }
            ViewMode::Structured => {}
        }
        if let Some(session_id) = &self.selected_session {
            let recovery = self
                .session_feed
                .applied_session(session_id)
                .and_then(|row| row.recovery.as_ref());
            if let Some(recovery) = recovery {
                if !self.session_feed.current_observation_applied()
                    || !self.session_feed.can_submit(session_id)
                    || !recovery.actions.stop
                {
                    self.info_dialog =
                        Some(InfoDialog::new("Stop Unavailable", &recovery.guidance));
                    return;
                }
            }
            if let Some(inst) = self.get_instance(session_id) {
                if recovery.is_none()
                    && matches!(
                        inst.status,
                        Status::Stopped | Status::Deleting | Status::Creating
                    )
                {
                    return;
                }
                let message = format!("Are you sure you want to stop '{}'?", inst.title);
                self.pending_stop_session = Some(match recovery {
                    Some(current) => StopIntent::Recovery {
                        id: session_id.clone(),
                        expected: current.expected.clone(),
                    },
                    None => StopIntent::Ordinary(session_id.clone()),
                });
                self.confirm_dialog = Some(
                    self.confirm_by_repeating(
                        ActionId::Stop,
                        "Stop Session",
                        &message,
                        "stop_session",
                    )
                    .buttons("Stop", "Cancel"),
                );
            }
        }
    }

    /// Confirm killing the visible terminal without stopping the agent.
    fn stop_terminal_selected(&mut self) {
        let Some(session_id) = self.selected_session.clone() else {
            return;
        };
        let Some(inst) = self.get_instance(&session_id) else {
            return;
        };
        // One place decides whether an auxiliary target is alive, because the
        // view mode picks which target this is.
        let terminal_running = matches!(
            self.auxiliary_presence_for_view(inst),
            crate::session::PanePresence::Alive | crate::session::PanePresence::Dead
        );
        if !terminal_running {
            return;
        }
        let message = format!(
            "Are you sure you want to kill the terminal for '{}'?",
            inst.title
        );
        let mode = self.effective_terminal_mode(&session_id);
        let target = match mode {
            TerminalMode::Host => crate::session::AuxiliaryTarget::Host { index: 0 },
            TerminalMode::Container => crate::session::AuxiliaryTarget::Container { index: 0 },
        };
        self.pending_stop_auxiliary = Some((
            session_id,
            crate::daemon::StopAuxiliaryBody {
                target,
                adoption: None,
            },
        ));
        self.confirm_dialog = Some(
            self.confirm_by_repeating(ActionId::Stop, "Kill Terminal", &message, "stop_auxiliary")
                .buttons("Kill", "Cancel"),
        );
    }

    /// Confirm killing the selected tool session without stopping the agent.
    fn stop_tool_selected(&mut self, tool_name: &str) {
        let Some(session_id) = self.selected_session.clone() else {
            return;
        };
        let Some(inst) = self.get_instance(&session_id) else {
            return;
        };
        let target = crate::session::AuxiliaryTarget::Tool {
            tool_name: tool_name.to_owned(),
        };
        let Some(pane) = inst
            .auxiliary
            .iter()
            .find(|observation| observation.target == target)
            .map(|observation| &observation.pane)
        else {
            self.info_dialog = Some(InfoDialog::new(
                "Kill Tool",
                "Tool ownership has not been observed yet. Wait for the runtime snapshot.",
            ));
            return;
        };
        let recovery_only = self
            .tool_configs
            .get(tool_name)
            .is_none_or(|config| config.background || config.command.trim().is_empty());
        let adoption = if recovery_only {
            None
        } else {
            pane.legacy_tool
                .as_ref()
                .map(|identity| crate::session::LegacyToolAdoption {
                    tmux_session: pane.tmux_session.clone().expect("legacy observation name"),
                    identity: identity.identity.clone(),
                    server: identity.server.clone(),
                    profile: inst.source_profile.clone(),
                    lifecycle_generation: inst.lifecycle_generation,
                })
        };
        let message = if let Some(adoption) = &adoption {
            format!("Adopt and kill legacy tool '{}' for '{}'\nRow: {} / {} / generation {}\nTmux: {} ({})\nThis confirmation assigns this exact unmarked pane to this tool before stopping it.",
                tool_name, inst.title, inst.source_profile, inst.id, inst.lifecycle_generation,
                adoption.tmux_session, adoption.identity)
        } else if recovery_only {
            format!(
                "Finish original cleanup for '{}' on '{}'?\nCurrent replacement panes will not be adopted.",
                tool_name, inst.title
            )
        } else {
            format!(
                "Are you sure you want to kill {} for '{}'?",
                tool_name, inst.title
            )
        };
        self.pending_stop_auxiliary = Some((
            session_id,
            crate::daemon::StopAuxiliaryBody { target, adoption },
        ));
        self.confirm_dialog = Some(
            self.confirm_by_repeating(ActionId::Stop, "Kill Tool", &message, "stop_auxiliary")
                .buttons("Kill", "Cancel"),
        );
    }

    fn open_diff_for_selected(&mut self) {
        // Open diff view - requires a selected session.
        let Some(session_id) = &self.selected_session else {
            self.info_dialog = Some(InfoDialog::new(
                "No Session Selected",
                "Select a session to view its diff.",
            ));
            return;
        };

        let Some(inst) = self.get_instance(session_id) else {
            self.info_dialog = Some(InfoDialog::new("Error", "Could not find session data."));
            return;
        };

        let session_id_owned = inst.id.clone();
        let profile = inst.source_profile.clone();
        // A single-repo workspace's cwd is the workspace dir, not a checkout, so
        // diff its one repo; the daemon routes an unnamed base write there too.
        let (repo_path, base_override, worktree_base) = match inst.all_repos() {
            [only] => (
                std::path::PathBuf::from(&only.worktree_path),
                only.base_branch_override.clone(),
                only.base_branch.clone(),
            ),
            _ => (
                std::path::PathBuf::from(&inst.project_path),
                inst.base_branch_override.clone(),
                inst.worktree_info
                    .as_ref()
                    .and_then(|w| w.base_branch.clone()),
            ),
        };

        // A session on a non-git project runs in place, so there is no repo to diff
        // against; say so rather than surfacing the git layer's raw error.
        if !crate::git::GitWorktree::is_git_repo(&repo_path) {
            self.info_dialog = Some(InfoDialog::new(
                "No Git Repository",
                "This session runs in place in a non-git directory, so there is no diff to show.",
            ));
            return;
        }

        self.diff_view = Some(DiffView::new_for_session(
            repo_path,
            Some(session_id_owned),
            profile,
            base_override,
            worktree_base,
        ));
    }

    /// Ask the daemon to auto-name the selected canonical session.
    fn auto_name_selected(&mut self) -> Option<Action> {
        let Some(id) = self.selected_session.clone() else {
            self.info_dialog = Some(InfoDialog::new(
                "No Session Selected",
                "Select a session to auto-name it.",
            ));
            return None;
        };
        Some(Action::SmartRenameNow(id))
    }

    /// R: the Connections hub. Its Web dashboard row reaches [`Self::open_serve`].
    fn open_connections(&mut self) {
        let web = self.connections_web_state(None);
        self.connections_view = Some(
            crate::tui::dialogs::ConnectionsView::new(self.daemon_attention(), web)
                .opened_by_serve(std::time::Instant::now()),
        );
    }

    /// The hub's Web dashboard row. `known` keeps a transport already read, so a refresh
    /// reads `serve.mode` only until it names one.
    pub(crate) fn connections_web_state(
        &self,
        known: Option<&crate::tui::dialogs::WebState>,
    ) -> crate::tui::dialogs::WebState {
        use crate::tui::dialogs::{served_via, WebState};
        if web_plugin_disabled() {
            WebState::Disabled
        } else if !self.serve_running {
            // A dashboard that came up another way since outranks a stored failure.
            if matches!(self.dashboard_launch, Some(DashboardLaunch::Failed { .. })) {
                WebState::Failed
            } else {
                WebState::Off
            }
        } else if let Some(WebState::On(Some(via))) = known {
            WebState::On(Some(via))
        } else {
            WebState::On(served_via())
        }
    }

    pub(crate) fn open_serve(&mut self) {
        if let Some(stop) = &self.dashboard_stop {
            self.serve_view = Some(ServeView::for_stop(stop.clone(), &mut self.serve_jobs));
            return;
        }
        if web_plugin_disabled() {
            self.info_dialog = Some(InfoDialog::new(
                "Web dashboard disabled",
                "The aoe.web plugin is disabled, so the web dashboard cannot \
                     be served.\n\n\
                     Re-enable it in Settings > Plugins (or run \
                     `aoe plugin enable aoe.web`), then open it again from R.",
            ));
            return;
        }
        let launch = self.dashboard_launch.take();
        self.dashboard_launch = launch
            .clone()
            .filter(|launch| matches!(launch, DashboardLaunch::Running { .. }));
        self.serve_view = Some(match launch {
            Some(launch) => ServeView::for_launch(launch, &mut self.serve_jobs),
            None => ServeView::new(&mut self.serve_jobs),
        });
    }

    pub(super) fn open_settings(&mut self) {
        let project_path = self
            .selected_session
            .as_ref()
            .and_then(|id| self.get_instance(id))
            .map(|inst| {
                if inst.workspace_info.is_some() {
                    repo_config::repo_config_source_path(inst.repo_config_path())
                        .to_string_lossy()
                        .into_owned()
                } else {
                    inst.project_path.clone()
                }
            });
        match SettingsView::new(&self.config_profile(), project_path) {
            Ok(view) => self.settings_view = Some(view),
            Err(e) => {
                tracing::error!(target: "tui.input", "Failed to open settings: {}", e);
                self.info_dialog = Some(InfoDialog::new(
                    "Error",
                    &format!("Failed to open settings: {}", e),
                ));
            }
        }
    }

    fn run_update(&mut self, update_info: Option<&crate::update::UpdateInfo>) -> Option<Action> {
        if let Some(info) = update_info {
            if info.available && self.update_confirm_dialog.is_none() {
                let method = match crate::update::install::detect_install_method() {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!(target: "tui.input", "update detection failed: {e}");
                        return None;
                    }
                };
                use crate::update::install::InstallMethod;
                if !matches!(
                    &method,
                    InstallMethod::Homebrew { .. } | InstallMethod::Tarball { .. }
                ) {
                    let msg = match &method {
                        InstallMethod::Nix => {
                            "Nix install: run `aoe update` in a terminal for instructions".to_string()
                        }
                        InstallMethod::Cargo => {
                            "Cargo install: run `cargo install --git https://github.com/agent-of-empires/agent-of-empires aoe`".to_string()
                        }
                        InstallMethod::Unknown { .. } => {
                            "Unknown install method: run `aoe update` in a terminal for instructions".to_string()
                        }
                        _ => unreachable!(),
                    };
                    return Some(Action::SetTransientStatus(msg));
                }
                let needs_sudo = matches!(
                    &method,
                    InstallMethod::Tarball { binary_path }
                        if !crate::update::install::parent_is_writable(binary_path)
                );
                self.update_confirm_dialog = Some(crate::tui::dialogs::UpdateConfirmDialog::new(
                    info.current_version.clone(),
                    info.latest_version.clone(),
                    method,
                    needs_sudo,
                ));
            }
        }
        None
    }

    fn toggle_container_for_selected(&mut self) {
        if let Some(id) = &self.selected_session {
            if let Some(inst) = self.get_instance(id) {
                if inst.is_sandboxed() {
                    let id = id.clone();
                    self.toggle_terminal_mode(&id);
                } else {
                    self.info_dialog = Some(InfoDialog::new(
                        "Not Available",
                        "Only sandboxed sessions support container terminals. This session runs directly on the host.",
                    ));
                }
            }
        }
    }

    fn bindings_ctx(&self, live_send: bool) -> bindings::Ctx {
        bindings::Ctx {
            view_mode: self.view_mode.clone(),
            has_search: !self.search_matches.is_empty(),
            session_selected: self.selected_session.is_some(),
            project_group_selected: self.project_group_at_cursor().is_some(),
            preview_scroll: live_send || (self.selected_is_trashed() && !self.system_health_open),
            session_filter_active: self.sessions_filter.is_active(),
        }
    }

    /// The preview-scroll actions live-send takes from the agent; every other registry
    /// chord relays to the pane.
    fn live_send_action(&self, key: &KeyEvent) -> Option<ActionId> {
        bindings::resolve(key, self.strict_hotkeys, &self.bindings_ctx(true))
            .filter(|id| super::keybinds::is_live_action(*id))
    }

    fn open_command_palette(&mut self) {
        crate::tui::telemetry::report_feature_use(
            crate::telemetry::feature_use::FeatureUse::CommandPalette,
        );
        // Preserve the session selected when the palette opened so a later feed
        // update cannot retarget a plugin command.
        self.command_palette_target_session = self.selected_session.clone();
        let mut entries: Vec<PaletteCommand> = builtin_commands(self.strict_hotkeys);

        // Quit lives in the registry but is excluded from `builtin_commands` (no palette
        // metadata) so it can sit in the Settings group at the end; add it here, still
        // routed through the shared action dispatch.
        entries.push(PaletteCommand {
            id: bindings::palette_id(ActionId::Quit),
            title: "Quit Agent of Empires".to_string(),
            group: PaletteGroup::Settings,
            keywords: vec!["exit", "close"],
            hotkey: bindings::label(ActionId::Quit, self.strict_hotkeys),
            state: None,
            payload: PaletteAction::Invoke(ActionId::Quit),
        });

        if !self.sandbox_login_listed() {
            let login = bindings::palette_id(ActionId::SandboxLogin);
            entries.retain(|entry| entry.id != login);
        }

        if self.home_terminal().is_some() {
            let command = PaletteCommand {
                id: "home-terminal",
                title: "Terminal: a shell on this computer".to_string(),
                group: PaletteGroup::Actions,
                keywords: vec!["shell", "home", "host"],
                hotkey: String::new(),
                state: None,
                payload: PaletteAction::OpenHomeTerminal,
            };
            // Equal matches keep this order, so "terminal" finds it before the paired one.
            let paired = bindings::palette_id(ActionId::AttachTerminal);
            let at = entries.iter().position(|entry| entry.id == paired);
            entries.insert(at.unwrap_or(entries.len()), command);
        }

        // Dynamic session/group entries, one per flat_items row, so the user can
        // fuzzy-search and jump to it. The state's word finds a session too.
        for item in &self.flat_items {
            match item {
                Item::Session { id, .. } => {
                    let Some(inst) = self.get_instance(id) else {
                        continue;
                    };
                    let state = SessionState::of(inst, self.idle_decay_window);
                    let title = if inst.group_path.is_empty() {
                        format!("{JUMP_TO_SESSION}{}", inst.title)
                    } else {
                        format!("{JUMP_TO_SESSION}{} ({})", inst.title, inst.group_path)
                    };
                    entries.push(PaletteCommand {
                        id: "jump-session",
                        title,
                        group: PaletteGroup::Sessions,
                        keywords: vec!["session", "jump", "select", state.text],
                        hotkey: String::new(),
                        state: Some(state),
                        payload: PaletteAction::JumpToSession(id.clone()),
                    });
                }
                Item::Group {
                    name,
                    path,
                    profile,
                    ..
                } => {
                    // The synthetic Archived header (and its Project-mode sub-folders)
                    // is not a real group, so skip it: the palette must not surface the
                    // sentinel path or offer Jump-to-group navigation the rest of the
                    // codebase disarms.
                    if crate::session::is_within_archived_section(path)
                        || crate::session::is_within_trash_section(path)
                        || crate::session::is_hidden_section_path(path)
                    {
                        continue;
                    }
                    // The parenthetical disambiguates org keys (owner vs owner@host);
                    // route it through the display mapper so a synthetic bucket's sentinel
                    // path never leaks (#3237).
                    let disambiguator = crate::session::project_group_display_name(path);
                    let label = if name.as_str() == disambiguator {
                        format!("Jump to group: {}", name)
                    } else {
                        format!("Jump to group: {} ({})", name, disambiguator)
                    };
                    entries.push(PaletteCommand {
                        id: "jump-group",
                        title: label,
                        group: PaletteGroup::Groups,
                        keywords: vec!["group", "jump"],
                        hotkey: String::new(),
                        state: None,
                        payload: PaletteAction::JumpToGroup {
                            path: path.clone(),
                            profile: profile.clone(),
                            group_by: self.group_by,
                        },
                    });
                }
                Item::Suggested { .. } | Item::PluginPage { .. } => {}
            }
        }
        entries.extend(self.selected_session_source_commands());

        // Tool session entries, sorted by name for stable palette ordering
        // (matches the tool picker dialog's alphabetical order).
        let mut tools_sorted: Vec<_> = self.tool_configs.iter().collect();
        tools_sorted.sort_by_key(|(name, _)| name.to_owned());
        for (name, config) in tools_sorted {
            let hotkey_label = config
                .hotkey
                .as_deref()
                .map(|h| format!(" [{}]", h))
                .unwrap_or_default();
            let title = if config.background {
                format!("Run: {}{}", name, hotkey_label)
            } else {
                format!("Open tool: {}{}", name, hotkey_label)
            };
            entries.push(PaletteCommand {
                id: "tool-session",
                title,
                group: PaletteGroup::Actions,
                keywords: vec!["tool", "session"],
                hotkey: String::new(),
                state: None,
                payload: PaletteAction::ToolSession(name.clone()),
            });
        }

        // Same-title plugin commands (from different plugins, or with different
        // dot-joined qualified ids) are indistinguishable unless their identifier
        // is shown. Count titles first so only ambiguous ones get disambiguated.
        let title_counts: std::collections::HashMap<&str, usize> = self
            .plugin_ui
            .commands
            .iter()
            .fold(std::collections::HashMap::new(), |mut acc, command| {
                *acc.entry(command.title.as_str()).or_insert(0) += 1;
                acc
            });

        for (index, command) in self.plugin_ui.commands.iter().enumerate() {
            let title = match (
                command.title.is_empty(),
                title_counts
                    .get(command.title.as_str())
                    .copied()
                    .unwrap_or(0)
                    > 1,
            ) {
                (true, _) => command.fqid.clone(),
                (false, true) => format!("{} ({})", command.title, command.fqid),
                (false, false) => command.title.clone(),
            };
            entries.push(PaletteCommand {
                id: "plugin-command",
                title,
                group: PaletteGroup::Actions,
                keywords: vec!["plugin"],
                hotkey: self.plugin_shortcut_label(index),
                state: None,
                payload: PaletteAction::PluginCommand {
                    fqid: command.fqid.clone(),
                },
            });
        }

        if self.web_dashboard_link().is_some() {
            entries.push(PaletteCommand {
                id: "open-web-dashboard",
                title: "Open web dashboard".to_string(),
                group: PaletteGroup::Actions,
                keywords: vec!["web", "dashboard", "browser", "serve"],
                hotkey: String::new(),
                state: None,
                payload: PaletteAction::OpenWebDashboard,
            });
        }

        self.command_palette = Some(CommandPaletteDialog::new(entries));
        self.update_palette_pages();
    }

    /// Tell the palette which pages can be searched now. True when that changed.
    pub(super) fn update_palette_pages(&mut self) -> bool {
        let Some(palette) = &mut self.command_palette else {
            return false;
        };
        let snapshot = &self.plugin_ui.snapshot;
        let pages = (snapshot.pages.iter())
            .filter(|page| page.search && !page.hidden)
            .map(|page| SearchPage {
                plugin_id: page.plugin_id.clone(),
                id: page.id.clone(),
                title: page.title.clone(),
                worker: page.search_worker.clone(),
            })
            .collect();
        palette.set_search_pages(pages)
    }

    /// Ask the plugins once the typing pauses, and show what they answered. True when the palette
    /// changed.
    pub fn tick_palette_search(&mut self, now: std::time::Instant) -> bool {
        let Some(palette) = &mut self.command_palette else {
            return false;
        };
        if let Some(query) = palette.take_due_search(now) {
            let answers = (self.session_feed).search_plugin_pages(palette.search_pages(), &query);
            palette.await_answers(answers);
        }
        palette.apply_answers()
    }

    /// Apply a palette pick: `Key` re-enters the action dispatch with the synthesized
    /// event (bypassing strict normalization, which the palette already accounts for),
    /// `JumpToSession` and `JumpToGroup` move the selection.
    fn dispatch_palette_action(
        &mut self,
        action: PaletteAction,
        update_info: Option<&crate::update::UpdateInfo>,
    ) -> Option<Action> {
        // The palette can be opened over live mode via the leader, but every command
        // steps out of the per-session relay: jumping navigates away and the others change
        // what is focused, while the preview follows `selected_session` and keystrokes
        // target `live_send`. Committing one while still live would desync the two, so
        // leave live mode first. Cancelling never reaches here, so Esc still returns to
        // live mode.
        if let Some(state) = self.live_send.clone() {
            self.exit_live_send_and_restore_sizing(&state);
        }
        match action {
            PaletteAction::Invoke(id) => {
                // The palette's model is "run the named action", so clear leftover
                // search state first: otherwise "New session" while a search is committed
                // would route the dual-purpose `n`/`N` into a search-cycle. `search_query`
                // goes too (#2676), so a later `refresh_search_matches` cannot resurrect
                // phantom matches.
                self.search_matches.clear();
                self.search_match_index = 0;
                self.search_query = Input::default();
                self.run_action(id, update_info)
            }
            PaletteAction::Activate => self.activate_selected_session(),
            PaletteAction::LiveSend => self.start_live_send(),
            PaletteAction::JumpToSession(id) => {
                self.jump_to_session_id(&id);
                None
            }
            PaletteAction::JumpToGroup {
                path,
                profile,
                group_by,
            } => {
                if group_by != self.group_by {
                    return None;
                }
                if let Some(idx) = self.flat_items.iter().position(|item| {
                    matches!(item, Item::Group { path: p, profile: pr, .. } if *p == path && *pr == profile)
                }) {
                    self.cursor = idx;
                    self.update_selected();
                }
                None
            }
            PaletteAction::ToolSession(tool_name) => self.activate_tool(tool_name, false),
            PaletteAction::OpenLink(url) => {
                self.open_link(&url);
                None
            }
            PaletteAction::OpenPluginLink { plugin_id, url } => {
                if self.source_link_is_current(&url, Some(&plugin_id)) {
                    self.open_record_link(&url);
                } else {
                    self.flash_status("That link is no longer available");
                }
                None
            }
            PaletteAction::OpenWebDashboard => {
                self.open_web_dashboard();
                None
            }
            PaletteAction::OpenHomeTerminal => {
                self.open_home_terminal();
                None
            }
            PaletteAction::OpenPageLink { page, link } => {
                self.open_page_link(&page, &link);
                None
            }
            PaletteAction::PluginCommand { fqid, .. } => {
                self.run_plugin_command_from_palette(&fqid)
            }
            PaletteAction::Cheat(message) => Some(Action::SetTransientStatus(message)),
        }
    }

    fn plugin_command_for_key(&self, key: &KeyEvent) -> Option<String> {
        self.plugin_ui
            .commands
            .iter()
            .enumerate()
            .find(|(index, command)| {
                command.keybinds.iter().any(|keybind| {
                    self.plugin_keybind_reaches(*index, keybind)
                        && bindings::keybind_matches(keybind, key)
                })
            })
            .map(|(_, command)| command.fqid.clone())
    }

    /// Whether `key_str` can run the command at `index` on Home: it parses, and
    /// no tool hotkey, core binding, app-level Quit, navigation key or earlier
    /// plugin command claims the same chord first.
    fn plugin_keybind_reaches(&self, index: usize, key_str: &str) -> bool {
        let Some(chord) = bindings::parse_chord(key_str) else {
            return false;
        };
        if super::keybinds::navigation_owner(&chord).is_some() {
            return false;
        }
        let mut modifiers = KeyModifiers::NONE;
        if chord.ctrl {
            modifiers |= KeyModifiers::CONTROL;
        }
        if chord.alt {
            modifiers |= KeyModifiers::ALT;
        }
        if chord.shift {
            modifiers |= KeyModifiers::SHIFT;
        }
        let key = KeyEvent::new(chord.code, modifiers);
        // Strict mode keeps a bare lowercase letter for typing: the guard at the end
        // of the key dispatch opens the compose dialog for it.
        if self.strict_hotkeys
            && modifiers == KeyModifiers::NONE
            && matches!(chord.code, KeyCode::Char(c) if c.is_ascii_lowercase())
        {
            return false;
        }
        // `App` probes Quit with modifiers stripped and consumes the key before Home
        // sees it, so Alt or Ctrl on Quit's key does not make it reachable.
        if bindings::is_bound(
            bindings::ActionId::Quit,
            self.strict_hotkeys,
            &KeyEvent::new(chord.code, KeyModifiers::NONE),
        ) {
            return false;
        }
        if self.match_tool_hotkey(&key).is_some()
            || bindings::resolve(&key, self.strict_hotkeys, &self.bindings_ctx(false)).is_some()
        {
            return false;
        }
        !self.plugin_ui.commands[..index].iter().any(|command| {
            command
                .keybinds
                .iter()
                .any(|keybind| bindings::keybind_matches(keybind, &key))
        })
    }

    /// First declared shortcut that actually runs the command at `index`.
    fn plugin_shortcut_label(&self, index: usize) -> String {
        self.plugin_ui
            .commands
            .get(index)
            .and_then(|command| {
                command
                    .keybinds
                    .iter()
                    .find(|keybind| self.plugin_keybind_reaches(index, keybind))
            })
            .cloned()
            .unwrap_or_default()
    }

    fn submit_plugin_link(&mut self, idx: usize) {
        let Some(picker) = self.plugin_link_picker_dialog.take() else {
            return;
        };
        let what = picker.what().to_string();
        if let Some(option) = picker.option(idx) {
            match &option.target {
                Ok(url) => self.open_plugin_link(url, option.is_absolute, &what),
                Err(error) => self.flash_status(format!("Could not open the link: {error}")),
            }
        }
    }

    fn run_plugin_command_from_keybind(&mut self, fqid: &str) -> Option<Action> {
        let session_id = self.selected_session.clone();
        self.run_plugin_command(fqid, session_id)
    }

    fn run_plugin_command_from_palette(&mut self, fqid: &str) -> Option<Action> {
        // Preserve the session captured when the palette opened. A later feed
        // update may have moved the selection, in which case running against the
        // new row would retarget the command; refuse instead.
        if self.selected_session != self.command_palette_target_session {
            self.info_dialog = Some(InfoDialog::new(
                "Session Changed",
                "The selected session changed while the command palette was open. Reopen the palette and run the command again.",
            ));
            return None;
        }
        let session_id = self.command_palette_target_session.clone();
        self.run_plugin_command(fqid, session_id)
    }

    fn run_plugin_command(&mut self, fqid: &str, session_id: Option<String>) -> Option<Action> {
        let Some(session_id) = session_id else {
            self.info_dialog = Some(InfoDialog::new(
                "Select a session first",
                "Plugin commands run in the selected session. Select a session, then run the command again.",
            ));
            return None;
        };
        // Reject an ambiguous or stale command id: the command must still be
        // owned by exactly one active plugin contribution.
        let command = {
            let mut owners = self
                .plugin_ui
                .commands
                .iter()
                .filter(|command| command.fqid == fqid);
            let Some(command) = owners.next().cloned() else {
                self.flash_status("That plugin command is no longer available");
                return None;
            };
            if owners.next().is_some() {
                self.flash_status("That plugin command is no longer available");
                return None;
            }
            command
        };
        if self
            .get_instance(&session_id)
            .is_some_and(|inst| inst.is_trashed())
        {
            self.flash_status("Plugin commands cannot run in a trashed session");
            return None;
        }
        match command.action {
            Some(aoe_plugin_api::ClientAction::OpenUiLink { slot, id }) => {
                let links =
                    self.plugin_ui
                        .snapshot
                        .links_for(&command.plugin_id, slot, &id, &session_id);
                if links.is_empty() {
                    self.flash_status("No link for this session yet");
                    return None;
                }
                // Resolve relative links against the dashboard origin captured
                // now, so a later poll that changes the origin cannot retarget a
                // pending choice. A declared link that cannot resolve stays in
                // the picker as an unavailable option.
                let origin = self.plugin_ui.dashboard_url.clone();
                let options: Vec<PluginLinkOption> = links
                    .into_iter()
                    .map(|(href, label)| {
                        let is_absolute = crate::util::is_http_url(&href);
                        let target = crate::tui::structured_view::dashboard_href::resolve_href(
                            origin.as_deref(),
                            &href,
                        )
                        .map_err(|error| error.to_string());
                        PluginLinkOption {
                            label,
                            target,
                            is_absolute,
                        }
                    })
                    .collect();
                if options.len() == 1 {
                    let option = options.into_iter().next().expect("one option");
                    match option.target {
                        Ok(url) => self.open_plugin_link(&url, option.is_absolute, &command.title),
                        Err(error) => {
                            self.flash_status(format!("Could not open the link: {error}"))
                        }
                    }
                } else {
                    self.plugin_link_picker_dialog =
                        Some(crate::tui::dialogs::PluginLinkPickerDialog::new(
                            command.title.clone(),
                            options,
                        ));
                }
            }
            None => match self.plugin_ui.invoke_command(fqid, &session_id) {
                Ok(()) => {}
                Err(crate::acp::client::HttpError::PluginJobActive) => {
                    self.flash_status("A plugin command is still running");
                }
                Err(error) => {
                    self.flash_status(format!("command failed: {error}"));
                }
            },
        }
        None
    }

    pub(super) fn jump_to_session_id(&mut self, id: &str) {
        if let Some(idx) = self
            .flat_items
            .iter()
            .position(|item| matches!(item, Item::Session { id: sid, .. } if sid == id))
        {
            self.cursor = idx;
            self.update_selected();
            return;
        }

        let previous = self.selected_session.clone();
        self.select_and_reveal_session(id);
        if self.selected_session != previous {
            self.preview_scroll_offset = 0;
            self.manual_unread_hold = None;
        }
    }

    pub(super) fn move_cursor(&mut self, delta: i32) {
        if self.flat_items.is_empty() {
            return;
        }

        let new_cursor = if delta < 0 {
            self.cursor.saturating_sub((-delta) as usize)
        } else {
            (self.cursor + delta as usize).min(self.flat_items.len() - 1)
        };

        self.cursor = new_cursor;
        // Keyboard nav overrides any prior hover: when a prediction layer eats the `Moved`
        // event that fires as the cursor leaves the list, the hover background stays
        // painted alongside the keyboard-selected row. handle_hover only clears
        // `mouse_pos` on an off-list Moved, so a keyboard transition must clear it here.
        self.mouse_pos = None;
        self.end_hover_preview();
        self.update_selected();
    }

    /// What `Enter` and a double-click do on the selected session: live mode, or the native
    /// view of a structured session. `None` for in-flight sessions and with nothing selected.
    pub(super) fn activate_selected_session(&mut self) -> Option<Action> {
        self.system_health_open = false;
        let id = self.selected_session.clone()?;
        if let Some(inst) = self.get_instance(&id).filter(|inst| inst.is_trashed()) {
            self.retained_focus = Some((id, inst.lifecycle_generation));
            return None;
        }
        self.start_live_send()
    }

    /// What `Tab` does on the selected session: attach the tmux pane on screen.
    pub(super) fn tab_attach_action(&mut self) -> Option<Action> {
        let id = self.selected_session.clone()?;
        if self.get_instance(&id).is_some_and(|inst| inst.is_trashed()) {
            return None;
        }
        if let Some(inst) = self.get_instance(&id) {
            if matches!(inst.status, Status::Deleting | Status::Creating) {
                return None;
            }
            // A structured agent pane is refused by Tab before this helper; its
            // auxiliary terminal/tool views still have daemon-owned tmux targets.
        }
        match self.view_mode {
            ViewMode::Structured => Some(Action::AttachSession(id)),
            ViewMode::Terminal => {
                let terminal_mode = if let Some(inst) = self.get_instance(&id) {
                    if inst.is_sandboxed() {
                        self.get_terminal_mode(&id)
                    } else {
                        TerminalMode::Host
                    }
                } else {
                    TerminalMode::Host
                };
                Some(Action::AttachTerminal(id, terminal_mode))
            }
            ViewMode::Tool(ref tool_name) => Some(Action::AttachToolSession(id, tool_name.clone())),
        }
    }

    pub(super) fn update_selected(&mut self) {
        if let Some(item) = self.flat_items.get(self.cursor) {
            let prev_session = self.selected_session.clone();
            match item {
                Item::Session { id, .. } => {
                    self.selected_session = Some(id.clone());
                    self.selected_group = None;
                    self.selected_group_profile = None;
                }
                Item::Group { path, .. } => {
                    self.selected_session = None;
                    if crate::session::is_within_archived_section(path)
                        || crate::session::is_within_trash_section(path)
                        || crate::session::is_hidden_section_path(path)
                    {
                        // The synthetic Archived section (and its Project-mode
                        // sub-folders) is not a real group and cannot be renamed, deleted,
                        // archived or moved. Leaving `selected_group` unset disarms every
                        // keybind that branches on `selected_group.is_some()` without each
                        // one special-casing the sentinel.
                        self.selected_group = None;
                        self.selected_group_profile = None;
                    } else {
                        self.selected_group = Some(path.clone());
                        self.selected_group_profile = self.profile_for_cursor(self.cursor);
                    }
                }
                Item::Suggested { .. } => {
                    self.selected_session = None;
                    self.selected_group = None;
                    self.selected_group_profile = None;
                    self.system_health_open = false;
                    self.ensure_suggestions_view();
                }
                Item::PluginPage { .. } => {
                    self.selected_session = None;
                    self.selected_group = None;
                    self.selected_group_profile = None;
                    self.system_health_open = false;
                }
            }
            if self.selected_session != prev_session {
                self.live_takeover = None;
                self.retained_preview = None;
                self.retained_focus = None;
                self.retained_scroll_offset = 0;
                self.system_health_open = false;
                self.preview_scroll_offset = 0;
                // A finalized preview selection pins to the previous pane's cells, so
                // carrying it into another session would paint a stale highlight and, since
                // a live selection freezes the preview, stop the new session's output from
                // following. Keystroke and click navigation drop it upstream; this also
                // covers programmatic reselects.
                self.clear_preview_selection();
                // Moving off a hand-flagged row ends its manual-unread hold, so returning
                // later dwell-clears like any other unread. Done at the cursor->selection
                // sync, which every navigation path runs through, so the release doesn't
                // hinge on a dwell tick firing during a quick hop.
                self.manual_unread_hold = None;
                // A selection change is a context change: a pending native
                // attachment was prepared for the row the user was on.
                self.cancel_native_attachment();
                // And the dwell of the row just left is no longer the dwell
                // being measured, so the timer behind it must not fire for the
                // new one.
                self.unread_dwell = None;
            }
        }
        self.sync_needs_you_kept();
        self.sync_sessions_filter_kept();
        let left_live_page = self.live_page().is_some_and(|live| {
            self.plugin_page_at_cursor().map(PageKey::of).as_ref() != Some(live)
        });
        if self.selected_is_trashed() || left_live_page {
            self.exit_live_send_if_active();
        }
        self.sync_home_terminal_kept();
    }

    /// Put the cursor back on `selected_session` after a `flat_items` rebuild. Mode flips
    /// reshape the list, so index-based clamping lands on whatever slid into the old slot;
    /// seeking by session id keeps focus on the row the user was looking at. Falls back to
    /// the clamp when there was no prior selection or the session left the flat list.
    pub(super) fn reseat_cursor_after_rebuild(&mut self) {
        if let Some(sid) = self.selected_session.clone() {
            for (idx, item) in self.flat_items.iter().enumerate() {
                if let Item::Session { id, .. } = item {
                    if *id == sid {
                        self.cursor = idx;
                        self.update_selected();
                        return;
                    }
                }
            }
            if let Some(header) = self.header_row_for_hidden_session(&sid) {
                self.cursor = header;
                self.update_selected();
                self.context_menu = None;
                return;
            }
        }
        if self.flat_items.is_empty() {
            self.cursor = 0;
            self.selected_session = None;
            self.selected_group = None;
            self.selected_group_profile = None;
            return;
        }
        self.cursor = self.cursor.min(self.flat_items.len().saturating_sub(1));
        self.update_selected();
    }

    pub(super) fn apply_sort_order(&mut self, new_order: SortOrder) {
        if new_order != self.sort_order {
            crate::tui::telemetry::report_feature_use(new_order.into());
        } else {
            self.sort_changes += 1;
        }
        self.show_sidebar_view(self.group_by, new_order);
        // The helper already reports refusal and restores the Daemon view when needed.
        _ = self.save_sidebar_view(crate::daemon::SidebarViewPatch {
            sort: Some(new_order),
            ..Default::default()
        });
    }

    pub(super) fn apply_group_by(&mut self, new_mode: GroupByMode) {
        crate::tui::telemetry::report_feature_use(new_mode.into());
        self.show_sidebar_view(new_mode, self.sort_order);
        _ = self.save_sidebar_view(crate::daemon::SidebarViewPatch {
            group_by: Some(new_mode),
            ..Default::default()
        });
    }

    pub(super) fn show_sidebar_view(&mut self, group_by: GroupByMode, sort_order: SortOrder) {
        if sort_order != self.sort_order {
            self.sort_changes += 1;
        }
        self.group_by = group_by;
        self.sort_order = sort_order;
        if self.search_active && !self.search_query.value().is_empty() {
            self.refresh_flat_items();
            self.update_search();
            if self.search_matches.is_empty() {
                self.reseat_cursor_after_rebuild();
            }
        } else {
            self.rebuild_flat_items();
            self.reseat_cursor_after_rebuild();
        }
    }

    /// The Daemon owns the choice: a connected one that refuses the write at once keeps its
    /// value, while an offline view keeps the pick.
    pub(super) fn save_sidebar_view(
        &mut self,
        patch: crate::daemon::SidebarViewPatch,
    ) -> anyhow::Result<()> {
        let result = self.session_feed.submit_sidebar_view(patch);
        if let Err(error) = &result {
            self.flash_status(format!("Grouping and sort not saved: {error}"));
            if !matches!(
                self.session_feed.mutation_block(),
                Some(crate::tui::session_feed::MutationBlock::Offline)
            ) {
                self.converge_sidebar_view();
            }
        }
        result
    }

    /// Show the applied snapshot's grouping and sort once no pick is on its way. With no
    /// snapshot, forget the baseline so the next one is adopted even when it repeats the value
    /// seen before. Returns whether the rows changed.
    pub(super) fn converge_sidebar_view(&mut self) -> bool {
        if self.session_feed.sidebar_view_pending() {
            return false;
        }
        let Some(view) = self
            .session_feed
            .applied_snapshot()
            .map(|snapshot| snapshot.contents.sidebar_view.clone())
        else {
            self.observed_sidebar_view = None;
            return false;
        };
        let seen = self.observed_sidebar_view.replace(view.clone());
        self.follow_sidebar_view(&view, seen.as_ref())
    }

    /// Follow the Daemon's grouping and sort when a snapshot changes it, unless this view's
    /// own change is still on its way there.
    pub(super) fn adopt_sidebar_view(&mut self, view: crate::session::config::SidebarView) {
        self.web_plugin_sort = view.web_plugin_sort.is_some();
        // Pending first: a value seen while this view's write is in flight stays unrecorded,
        // so the next snapshot still counts as a change.
        if self.session_feed.sidebar_view_pending()
            || self.observed_sidebar_view.as_ref() == Some(&view)
        {
            return;
        }
        let seen = self.observed_sidebar_view.replace(view.clone());
        self.follow_sidebar_view(&view, seen.as_ref());
    }

    /// Show the Daemon's grouping and sort, saying which Client changed them when another
    /// kind of Client did and the list on screen moved. Only a change from `seen`, the value
    /// last observed, is named, so a refused local pick falling back is not blamed on a peer.
    /// Returns whether anything changed.
    pub(super) fn follow_sidebar_view(
        &mut self,
        view: &crate::session::config::SidebarView,
        seen: Option<&crate::session::config::SidebarView>,
    ) -> bool {
        use crate::session::config::ClientKind;
        if (view.group_by, view.sort) == (self.group_by, self.sort_order) {
            return false;
        }
        let before = self.visible_list();
        let shown = (self.group_by, self.sort_order);
        self.show_sidebar_view(view.group_by, view.sort);
        let place = match view.changed_by {
            Some(ClientKind::Web) => "on the web",
            Some(ClientKind::Tui) | None => return true,
        };
        let Some(seen) = seen else {
            return true;
        };
        // Name only what moved on screen and since `seen`; a local pick already showing a value
        // is not the peer's change.
        let grouping = seen.group_by != view.group_by && shown.0 != view.group_by;
        let sort = seen.sort != view.sort && shown.1 != view.sort;
        if (grouping || sort) && self.visible_list() != before {
            let what = match (grouping, sort) {
                (true, true) => "Grouping and sort",
                (true, false) => "Grouping",
                _ => "Sort",
            };
            self.flash_status(format!("{what} changed {place}"));
        }
        true
    }

    /// The rows and headers on screen, in order.
    fn visible_list(&self) -> Vec<(bool, Option<String>, String)> {
        self.flat_items
            .iter()
            .filter_map(|item| match item {
                Item::Group { path, profile, .. } => Some((true, profile.clone(), path.clone())),
                Item::Session { id, .. } => Some((false, None, id.clone())),
                Item::Suggested { .. } | Item::PluginPage { .. } => None,
            })
            .collect()
    }

    /// Info-dialog copy for a rename/delete attempted on a header under the Repository grouping.
    /// `None` under Groups, where the caller proceeds with its normal flow.
    pub(super) fn automatic_group_hint(&self, path: &str) -> Option<(String, String)> {
        if self.group_by == GroupByMode::Group {
            return None;
        }
        let toggle = self.key_label(ActionId::GroupBy);
        let how = |what: &str| {
            if toggle.is_empty() {
                format!("Pick the Groups grouping to {what}.")
            } else {
                format!("Press {toggle} and pick Groups to {what}.")
            }
        };
        let nested_group = !crate::session::is_synthetic_project_header(path)
            && super::rows::split_project_view_path(path).1.is_some();
        Some(if nested_group {
            (
                "Switch to Groups to Manage".to_string(),
                format!("This is one of your Groups. {}", how("rename or delete it")),
            )
        } else {
            (
                "Cannot Modify Repository Headers".to_string(),
                format!("Repository headers are automatic. {}", how("manage groups")),
            )
        })
    }

    fn collapse_group_at_cursor(&mut self) {
        if let Some(Item::Group {
            path,
            collapsed: false,
            ..
        }) = self.flat_items.get(self.cursor)
        {
            let path = path.clone();
            self.toggle_group_collapsed(&path);
        }
    }

    fn toggle_group_collapsed(&mut self, path: &str) {
        // The synthetic Archived section is not in any GroupTree; its collapsed state
        // lives on HomeView. Route here before either branch mutates a nonexistent group.
        if crate::session::is_archived_section_path(path) {
            self.toggle_archived_section();
            return;
        }
        if crate::session::is_trash_section_path(path) {
            self.toggle_trashed_section();
            return;
        }
        if crate::session::is_hidden_section_path(path) {
            self.toggle_hidden_section();
            return;
        }
        if self.group_by == GroupByMode::Project {
            let collapsed = self
                .project_group_collapsed
                .get(path)
                .copied()
                .unwrap_or(false);
            self.project_group_collapsed
                .insert(path.to_string(), !collapsed);
            self.rebuild_flat_items();
            self.save_project_group_collapsed();
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            let group = self.canonical_group_location(path)?;
            let collapsed = self
                .session_feed
                .applied_snapshot()
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .contents
                        .profiles
                        .iter()
                        .find(|profile| profile.name == group.profile)
                })
                .and_then(|profile| {
                    profile
                        .groups
                        .iter()
                        .find(|candidate| candidate.path == path)
                })
                .is_some_and(|candidate| candidate.collapsed);
            self.set_group_collapsed(group, !collapsed, NamespaceIntent::Plain)
        })();
        if let Err(error) = result {
            self.info_dialog = Some(InfoDialog::new(
                "Could Not Collapse Group",
                &error.to_string(),
            ));
        }
    }

    /// Forward one wheel notch to the previewed full-screen pane so it scrolls its own
    /// content, as a terminal does on direct attach. Active in live-send and passive
    /// preview alike: the alternate screen has no scrollback, so the capture-window scroll
    /// is inert there and forwarding is the only way to reach the agent's history.
    /// Branched on what the app asked for (see `wheel_forward_key`):
    ///
    /// * **Mouse tracking on**: forward as a mouse event, SGR 1006 or legacy X10 per
    ///   `mouse_sgr`. The pane is sized to the preview rect in both modes, so the mapped
    ///   coordinates land inside it.
    /// * **Mouse tracking off**: send `PageUp`/`PageDown`, not arrows, which a full-screen
    ///   app reads as cursor or history navigation (#2407).
    ///
    /// Normal-buffer panes get `None` from `wheel_forward_key`, leaving the caller's
    /// capture-window scroll, which reaches real scrollback there. In live-send the key
    /// rides the ordered `LiveSendWorker` to stay in sequence with typed keystrokes; in
    /// passive preview it goes out as a one-shot fork. True when forwarded.
    fn forward_wheel_to_preview(&self, up: bool, col: u16, row: u16, count: usize) -> bool {
        if self.selected_is_trashed() {
            return false;
        }
        let cursor = self.active_preview_cursor();
        let Some(cursor) = cursor else { return false };
        let Some(single) = wheel_forward_key(&cursor, up, self.preview_text_view, col, row) else {
            return false;
        };
        let batched = if count == 1 {
            single
        } else {
            match single {
                live_send::TmuxKey::HexBytes(bytes) => {
                    let mut out = Vec::with_capacity(bytes.len() * count);
                    for _ in 0..count {
                        out.extend_from_slice(&bytes);
                    }
                    live_send::TmuxKey::HexBytes(out)
                }
                live_send::TmuxKey::NamedRepeat { name, count: per } => {
                    live_send::TmuxKey::NamedRepeat {
                        name,
                        count: per.saturating_mul(count),
                    }
                }
                live_send::TmuxKey::Named(name) => live_send::TmuxKey::NamedRepeat { name, count },
                other => other,
            }
        };
        self.send_to_preview_pane(batched)
    }

    /// During an edge-held selection over a full-screen agent the capture-window scroll
    /// is inert, so forward what one wheel notch would send and scroll the agent's own
    /// transcript. Reuses `wheel_forward_key`, so a mouse-tracking app gets a wheel report
    /// at the held cell and a no-mouse app gets `PageUp`/`PageDown`, and its
    /// alternate-screen gate keeps scroll input out of a normal-buffer shell. `up` picks
    /// the direction; `col`/`row` is the held cell. True when something was sent.
    fn forward_scroll_to_preview(&self, up: bool, col: u16, row: u16) -> bool {
        if self.selected_is_trashed() {
            return false;
        }
        let Some(cursor) = self.active_preview_cursor() else {
            return false;
        };
        let Some(key) = wheel_forward_key(&cursor, up, self.preview_text_view, col, row) else {
            return false;
        };
        self.send_to_preview_pane(key)
    }

    fn preview_accepts_input(&self) -> bool {
        let shown = match self.selected_session.as_deref() {
            Some(id) => self.get_instance(id).is_some_and(|i| !i.is_trashed()),
            None => self.plugin_page_at_cursor().is_some(),
        };
        shown
            && self.session_feed.native_interaction_available()
            && self.active_preview_cache().session_id == self.preview_owner()
            && self.active_preview_cursor().is_some()
    }

    /// Keep forwarded input on the current preview owner's pane.
    fn send_to_preview_pane(&self, key: live_send::TmuxKey) -> bool {
        if !self.preview_accepts_input() {
            return false;
        }
        let Some(target) = self.preview_capture_target.as_deref() else {
            return false;
        };
        if let (Some(worker), Some(live)) = (&self.live_send_worker, &self.live_send) {
            if live.tmux_name.as_str() == target {
                worker.send(key);
                return true;
            }
        }
        let Some(lease) = self.session_feed.native_input_lease() else {
            return false;
        };
        let Some(receipt) = &self.active_preview_cache().input_receipt else {
            return false;
        };
        live_send::send_key_oneshot(target, receipt.clone(), key, lease)
    }

    /// The previewed agent's cursor when a mouse button event over the preview should go
    /// to it instead of driving aoe's UI: the pane must be a full-screen app with mouse
    /// tracking on, the same gate as the wheel's mouse-byte branch. Works in passive
    /// preview too, where `send_to_preview_pane` forks a one-shot send. `None` lets the
    /// event fall through to aoe's handlers; Shift is the caller's escape hatch. The
    /// cursor comes back so the caller can read `mouse_sgr` for the encoding.
    fn preview_forwards_mouse(&self) -> Option<crate::tmux::PaneCursor> {
        if self.selected_is_trashed() {
            return None;
        }
        let cursor = self.active_preview_cursor()?;
        (cursor.alternate_on && cursor.mouse_tracking).then_some(cursor)
    }

    /// Forward a mouse button event (press / release / drag) over the preview to the
    /// previewed agent, as a direct tmux attach would. A Shift-held event returns `false`
    /// and falls through to aoe's own text-selection. Wheel and bare-motion events have
    /// their own paths (`forward_wheel_to_preview`, `forward_hover_to_preview`).
    ///
    /// A held button is tracked in `mouse_forward_btn` so its drag and release reach the
    /// agent even if the pointer leaves the preview rect, which keeps the agent from
    /// seeing a stuck button.
    pub fn forward_mouse_to_preview(
        &mut self,
        kind: crossterm::event::MouseEventKind,
        modifiers: crossterm::event::KeyModifiers,
        col: u16,
        row: u16,
    ) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};
        if !self.preview_accepts_input() {
            self.mouse_forward_btn = None;
            return false;
        }
        let base = |b: MouseButton| match b {
            MouseButton::Left => 0u16,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        };
        // Decide (button, release, motion) and whether this event even starts
        // or continues a forwarded gesture.
        let (base_button, release, motion) = match kind {
            MouseEventKind::Down(b) => {
                if modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
                    return false; // Shift+press => aoe selection
                }
                // A modal over the preview owns the click (dismiss / button).
                if self.has_non_live_send_overlay() {
                    return false;
                }
                if !self.hit_preview(col, row) {
                    return false;
                }
                (base(b), false, false)
            }
            // A drag / release only forwards if its press was forwarded (we're
            // mid-gesture); position is no longer gated so the release lands.
            MouseEventKind::Drag(b) if self.mouse_forward_btn.is_some() => (base(b), false, true),
            MouseEventKind::Up(b) if self.mouse_forward_btn.is_some() => (base(b), true, false),
            _ => return false,
        };
        // The single mouse-forwarding gate shared by press/drag/release: a press over a
        // non-mouse pane bails here, and a gesture whose pane stopped being a mouse agent
        // mid-drag drops its tracked button rather than stranding it.
        let Some(cursor) = self.preview_forwards_mouse() else {
            self.mouse_forward_btn = None;
            return false;
        };
        // On a composited preview only pane 0 takes input, so a press outside it must not
        // open a gesture: forwarding would report the click at a clamped cell pane 0 never
        // saw. Drags and releases stay ungated so a gesture begun on pane 0 completes.
        let press = !release && !motion;
        if press && mouse_target(&cursor, self.preview_text_view, col, row).is_none() {
            self.mouse_forward_btn = None;
            return false;
        }
        let bytes = mouse_event_bytes(
            base_button,
            release,
            motion,
            cursor.mouse_sgr,
            mouse_pane(&cursor, self.preview_text_view).cell(col, row),
        );
        if !self.send_to_preview_pane(live_send::TmuxKey::HexBytes(bytes)) {
            self.mouse_forward_btn = None;
            return false;
        }
        self.mouse_forward_btn = if release { None } else { Some(base_button) };
        true
    }

    /// Forward a bare mouse-motion event to a previewed agent in any-event tracking (DEC
    /// 1003), so its hover-driven UI works in the preview as it does over a direct attach.
    /// Active in live-send and passive preview. Deduped per mapped pane cell, since
    /// crossterm can re-report a cell and one report per cell crossed is what a real
    /// terminal delivers. Unlike `forward_mouse_to_preview` it never consumes the event,
    /// so aoe's own hover handling still runs. True when a report was sent.
    pub fn forward_hover_to_preview(&mut self, col: u16, row: u16) -> bool {
        if !self.preview_accepts_input()
            || self.has_non_live_send_overlay()
            || !self.hit_preview(col, row)
        {
            self.hover_forward_cell = None;
            return false;
        }
        let Some(cursor) = self.active_preview_cursor() else {
            return false;
        };
        let view = self.preview_text_view;
        let Some(bytes) = hover_forward_bytes(&cursor, view, col, row) else {
            return false;
        };
        let cell = map_pane_cell(view.pane, col, row);
        if self.hover_forward_cell == Some(cell) {
            return false;
        }
        if !self.send_to_preview_pane(live_send::TmuxKey::HexBytes(bytes)) {
            self.hover_forward_cell = None;
            return false;
        }
        self.hover_forward_cell = Some(cell);
        true
    }

    pub(in crate::tui) fn can_coalesce_preview_wheel(&self, col: u16, row: u16) -> bool {
        self.hit_preview(col, row) && !self.suggestions_pane_shown()
    }

    pub fn handle_scroll_up(&mut self, col: u16, row: u16) -> bool {
        self.handle_scroll_up_n(col, row, 1)
    }

    pub fn handle_scroll_up_n(&mut self, col: u16, row: u16, count: usize) -> bool {
        if count == 0 {
            return false;
        }
        let count = count.clamp(1, super::PREVIEW_WHEEL_MAX_BATCH);
        let step: u16 = 3u16.saturating_mul(count as u16);
        // Settings is a full-screen takeover with its own scrollable fields panel, so the
        // wheel drives it wherever the now-hidden list/preview rects were. Checked before
        // the routing below, which would swallow the wheel via `has_dialog()`.
        if let Some(view) = &mut self.settings_view {
            let mut changed = false;
            for _ in 0..count {
                changed |= view.handle_wheel_scroll(true);
            }
            return changed;
        }
        if self.show_help {
            self.help_scroll = self.help_scroll.saturating_sub(step);
            return true;
        }
        if self.system_health_open && self.hit_preview(col, row) {
            self.system_health_scroll = self.system_health_scroll.saturating_sub(usize::from(step));
            return true;
        }
        // A preview selection is anchored to absolute scrollback lines, not screen cells,
        // so scrolling does not invalidate it and it is deliberately not cleared here.
        if let Some(ref mut diff) = self.diff_view {
            if diff.has_modal() {
                return false;
            }
            diff.scroll_up(step);
            return true;
        }
        // Live-send lets the user scroll the preview to read agent history without
        // exiting, but list scroll is suppressed: changing the selection mid-live-send
        // would silently aim the next keystroke at another pane. Other modals swallow
        // scroll entirely.
        if self.live_send.is_some() {
            if !self.hit_preview(col, row) {
                return false;
            }
        } else {
            if self.has_dialog() {
                return false;
            }
            if self.hit_list(col, row) {
                self.move_cursor(-(count as i32));
                return true;
            }
            if !self.hit_preview(col, row) {
                return false;
            }
        }
        if self.suggestions_pane_shown() {
            if let Some(view) = &mut self.suggestions_view {
                return view.handle_wheel(false, col, row);
            }
            return false;
        }
        if self.preview_owner().is_none() {
            return false;
        }
        if self.selected_is_trashed() {
            return self.scroll_preview_offset(i32::from(step));
        }
        // Full-screen app: send the wheel to it rather than scrolling the irrelevant
        // normal-buffer capture. Fires in live-send and passive preview.
        if self.forward_wheel_to_preview(true, col, row, count) {
            self.preview_scroll_offset = 0;
            return true;
        }

        let active_cache = self.active_preview_cache();
        let visible_height = active_cache.dimensions.1.saturating_sub(1) as usize;
        let real_max = active_cache.captured_lines.saturating_sub(visible_height) as u16;
        self.seed_preview_scroll_from_view();
        self.preview_click_seed = None;

        let new_offset = self.preview_scroll_offset.saturating_add(step);
        let clamped = new_offset.min(real_max);
        if clamped == self.preview_scroll_offset {
            return false;
        }
        self.preview_scroll_offset = clamped;
        self.preview_explicit_tail = false;
        true
    }

    /// Map a `(col, row)` inside the list's inner rect to a `flat_items` index, or `None`
    /// for rows that resolve to no item (search bar, `[N more]` indicators, empty list,
    /// outside the rect, dialog open, diff view). Shared by `handle_click` and
    /// `hovered_index` so selection and hover use the same math.
    ///
    /// Live-send is deliberately not treated as a blocking dialog: `has_dialog()` is true
    /// during live mode so other surfaces stay frozen, but clicking a list row is how the
    /// user switches the live target.
    pub(super) fn resolve_row_to_index(&self, col: u16, row: u16) -> Option<usize> {
        if self.diff_view.is_some() || self.has_non_live_send_overlay() {
            return None;
        }
        if self.flat_items.is_empty() {
            return None;
        }
        // The list and the pinned shelf render in two rects with their own scroll
        // windows, so a click resolves within the region it lands in.
        let list_len = self.shelf_start().unwrap_or(self.flat_items.len());
        let at = Position::from((col, row));
        let (region, rows, height) =
            if self.shelf_inner_area.height > 0 && self.shelf_inner_area.contains(at) {
                let shelf = self.shelf_inner_area;
                (
                    shelf,
                    list_len..self.flat_items.len(),
                    shelf.height as usize,
                )
            } else {
                let inner = self.list_inner_area;
                let search_rows = u16::from(self.search_bar_visible());
                if !inner.contains(at) || row + search_rows >= inner.bottom() {
                    return None;
                }
                (inner, 0..list_len, (inner.height - search_rows) as usize)
            };

        let (scroll, heights) = self.region_scroll(rows.clone(), height);
        let mut line =
            ((row - region.y) as usize).checked_sub(usize::from(scroll.has_more_above))?;
        // A click on a subagent line resolves to its session row.
        for (idx, height) in rows
            .zip(heights)
            .skip(scroll.scroll_offset)
            .take(scroll.list_visible)
        {
            if line < height {
                return Some(idx);
            }
            line -= height;
        }
        None
    }

    /// The hovered `flat_items` index from the last mouse position, `None` off the list or
    /// over a row that resolves to no item. Recomputed per call so a wheel scroll moves
    /// the hover with the items under the cursor.
    pub(super) fn hovered_index(&self) -> Option<usize> {
        self.mouse_pos
            .and_then(|(c, r)| self.resolve_row_to_index(c, r))
    }

    /// Handle a right-click at `(col, row)`: on a sidebar row, move the cursor there (so
    /// Rename/Delete target what was clicked) and open the context menu anchored to the
    /// click, which the renderer clamps into view.
    ///
    /// True when a menu opened. A real row opens the per-row Rename/Delete menu, empty
    /// space inside the list opens the empty-sidebar menu, and anywhere else is a no-op so
    /// the caller falls through.
    pub fn handle_right_click(&mut self, col: u16, row: u16) -> bool {
        // `resolve_row_to_index` already short-circuits while any non-live-send overlay is
        // open and inside the diff takeover, so no extra gating here.
        let anchor = (col.saturating_add(1), row.saturating_add(1));
        if let Some(clicked) = self.resolve_row_to_index(col, row) {
            if self.cursor != clicked {
                let target = self.flat_items[clicked].clone();
                self.cursor = clicked;
                self.update_selected();
                // Selecting can drop the row the cursor left and shift the clicked one, or
                // drop the clicked header itself; then no menu opens.
                match self
                    .flat_items
                    .iter()
                    .position(|item| same_row(item, &target))
                {
                    Some(at) if at == self.cursor => {}
                    _ => return true,
                }
            }
            let idx = self.cursor;
            // Every menu entry would be refused on the creating stub, so say why
            // instead of opening a menu that can only fail.
            if self.is_creating_stub_selected() {
                self.flash_status("Still creating this session; it has no runtime yet");
                return true;
            }
            // Mirror the web sidebar's row-aware copy so a group row reads as "Rename
            // Group / Delete Group".
            // The synthetic Trash / Archived headers are `Item::Group` rows but not user
            // groups, so route them to the bulk menus (Empty Trash / Restore All /
            // collapse), keyed off the sentinel path and the section's collapsed state.
            // Only the exact top-level headers qualify; nested project sub-folders keep
            // normal group handling, since the bulk actions would act on the whole
            // section.
            if let super::Item::Group {
                path, collapsed, ..
            } = &self.flat_items[idx]
            {
                if crate::session::is_trash_section_path(path) {
                    self.context_menu =
                        Some(ContextMenuDialog::for_trash_section(anchor, *collapsed));
                    return true;
                }
                if crate::session::is_archived_section_path(path) {
                    self.context_menu =
                        Some(ContextMenuDialog::for_archived_section(anchor, *collapsed));
                    return true;
                }
                if crate::session::is_hidden_section_path(path) {
                    self.context_menu =
                        Some(ContextMenuDialog::for_hidden_section(anchor, *collapsed));
                    return true;
                }
            }
            if let super::Item::Session { id, .. } = &self.flat_items[idx] {
                if let Some(inst) = self.get_instance(id).filter(|inst| inst.is_trashed()) {
                    self.context_menu = Some(
                        ContextMenuDialog::for_trashed_session(anchor, inst.has_pending_trash())
                            .with_session_target(
                                &inst.id,
                                &inst.source_profile,
                                inst.lifecycle_generation,
                                self.session_feed.applied_epoch(),
                            ),
                    );
                    return true;
                }
            }
            if let super::Item::PluginPage { page, .. } = &self.flat_items[idx] {
                let menu = if page.is_home_terminal() {
                    ContextMenuDialog::for_home_terminal(anchor)
                } else {
                    let approved = page.state != TerminalPageState::NeedsApproval;
                    ContextMenuDialog::for_plugin_page(anchor, approved)
                };
                self.unfocus_suggestions();
                self.exit_live_send_if_active();
                self.context_menu = Some(menu);
                return true;
            }
            // The Suggested row has no session or group actions to offer.
            if matches!(self.flat_items[idx], super::Item::Suggested { .. }) {
                return true;
            }
            let is_group = matches!(self.flat_items[idx], super::Item::Group { .. });
            // A real project header in project view gets the pin menu; the cursor was
            // just moved onto this row, so `project_group_at_cursor` reflects it.
            // Manual and synthetic group rows keep Rename/Delete.
            let project_label = self.project_group_at_cursor();
            let menu = if let Some(label) = project_label {
                ContextMenuDialog::for_project_group(anchor, self.is_project_label_pinned(&label))
            } else if is_group {
                ContextMenuDialog::for_group(anchor)
            } else {
                let (is_archived, is_snoozed, is_unread) = match &self.flat_items[idx] {
                    super::Item::Session { id, .. } => self
                        .get_instance(id)
                        .map(|inst| (inst.is_archived(), inst.is_snoozed(), inst.is_unread()))
                        .unwrap_or((false, false, false)),
                    _ => (false, false, false),
                };
                // Snooze acts on a session row in any sort order, matching `'h'`.
                // A group header has no session, so it keeps `h` for collapse.
                let snooze = matches!(self.flat_items[idx], super::Item::Session { .. })
                    .then_some(is_snoozed);
                // The unread toggle is always-on (any sort), so it shows
                // whenever the feature is enabled.
                let unread = crate::session::unread_enabled().then_some(is_unread);
                // Show "Fork session" only when the agent can actually fork, so
                // a resume-only agent doesn't offer an action the palette would
                // refuse. Matches the web sidebar's `acp_can_fork` gating.
                let can_fork = match &self.flat_items[idx] {
                    super::Item::Session { id, .. } => self.session_can_fork(id),
                    _ => false,
                };
                // View switching mirrors the web sidebar's per-session
                // switch action: offered when a structured session can go
                // back to a terminal, or a terminal session's tool is
                // ACP-capable. The swap runs through the daemon.
                let switch_view = match &self.flat_items[idx] {
                    super::Item::Session { id, .. } => self.session_switch_view_target(id),
                    _ => None,
                };
                let menu = ContextMenuDialog::for_session(
                    anchor,
                    is_archived,
                    snooze,
                    unread,
                    can_fork,
                    switch_view,
                )
                .with_recovery(
                    self.selected_session
                        .as_deref()
                        .and_then(|id| self.session_feed.applied_session(id))
                        .and_then(|row| row.recovery.as_ref()),
                    self.session_feed.current_observation_applied(),
                    self.selected_session
                        .as_deref()
                        .is_some_and(|id| self.session_feed.can_submit(id)),
                );
                match &self.flat_items[idx] {
                    super::Item::Session { id, .. } => match self.get_instance(id) {
                        Some(inst) => {
                            let links = self
                                .session_source_links(inst)
                                .into_iter()
                                .map(|link| (link.menu_label(), link.url, link.plugin_id))
                                .collect::<Vec<_>>();
                            menu.with_mcp_access(id, inst.mcp_access)
                                .with_source_links(links)
                        }
                        None => menu,
                    },
                    _ => menu,
                }
            };
            self.context_menu = Some(match self.hide_target_at_cursor() {
                Some(target) => menu.with_hide(target),
                None => menu,
            });
            return true;
        }
        // No row resolved. If the click landed inside the list panel
        // anyway (empty space below the last session, or an empty
        // list), surface the empty-sidebar menu so the mouse-only path
        // can reach the n/o/g entry points. Gated on no other overlay
        // being open and the diff view not taking over the panel.
        if self.has_non_live_send_overlay() || self.diff_view.is_some() {
            return false;
        }
        if !self.list_inner_area.contains(Position::from((col, row))) {
            return false;
        }
        self.context_menu = Some(ContextMenuDialog::for_empty_sidebar(anchor));
        true
    }

    /// Route a left-click into the context menu, if it's open. Three
    /// outcomes from the menu's perspective:
    ///   - click on a Rename / Delete row: dispatch the action (which
    ///     opens the matching follow-up dialog) and close the menu,
    ///   - click on the menu's border (or anywhere inside that isn't a
    ///     row): keep it open,
    ///   - click outside the menu: close it.
    ///
    /// In all three cases the click is "consumed"; the caller must not
    /// fall through to the list / preview / dialog handlers underneath.
    /// Returns true when the menu existed (and consumed the click).
    pub fn handle_context_menu_click(&mut self, col: u16, row: u16) -> bool {
        let Some(menu) = &mut self.context_menu else {
            return false;
        };
        match menu.handle_click(col, row) {
            None => {
                self.context_menu = None;
            }
            Some(DialogResult::Continue) => {
                // Inside the menu but not on a row (border): keep open.
            }
            Some(DialogResult::Cancel) => {
                self.context_menu = None;
            }
            Some(DialogResult::Submit(action)) => {
                self.dispatch_context_menu_action(action);
            }
        }
        true
    }

    /// Single dispatcher for every `ContextMenuAction` so the keyboard
    /// path (Enter / r / d / n / o / g on an open menu) and the mouse
    /// path (click on a menu row) execute the exact same helpers. Any
    /// new menu action needs to be wired here once, not at each call
    /// site.
    pub(in crate::tui) fn dispatch_context_menu_action(&mut self, action: ContextMenuAction) {
        let menu = self.context_menu.take();
        let reach_target = menu
            .as_ref()
            .and_then(ContextMenuDialog::reach_target)
            .map(str::to_owned);
        let source_link = match action {
            ContextMenuAction::OpenSource(index) => menu.as_ref().and_then(|menu| {
                menu.source_link(index)
                    .map(|(url, plugin_id)| (url.to_owned(), plugin_id.map(str::to_owned)))
            }),
            _ => None,
        };
        if let Some(target) = menu.as_ref().and_then(ContextMenuDialog::session_target) {
            let valid = target
                .epoch
                .as_deref()
                .is_some_and(|epoch| self.session_feed.applied_epoch() == Some(epoch))
                && self.selected_session.as_ref() == Some(&target.id)
                && self.get_instance(&target.id).is_some_and(|inst| {
                    inst.source_profile == target.profile
                        && inst.lifecycle_generation == target.generation
                        && inst.is_trashed()
                })
                && self
                    .session_feed
                    .applied_session(&target.id)
                    .is_some_and(|row| {
                        row.profile == target.profile
                            && row.lifecycle_generation == target.generation
                            && row.trashed_at.is_some()
                    });
            if !valid {
                self.flash_status("Session changed; reopen the context menu");
                return;
            }
        }
        if self.selected_is_trashed()
            && !matches!(
                action,
                ContextMenuAction::Restore
                    | ContextMenuAction::Delete
                    | ContextMenuAction::RetryTrash
                    | ContextMenuAction::NewSession
                    | ContextMenuAction::OpenSortPicker
                    | ContextMenuAction::OpenGroupPicker
            )
        {
            return;
        }
        // The creating stub has no actions yet, so opening a menu whose every
        // entry would refuse it is worse than saying why. Same refusal as
        // `run_action`, which the menu is the second dispatcher for.
        if self.is_creating_stub_selected() {
            self.flash_status("Still creating this session; it has no runtime yet");
            return;
        }
        if let Some(feature) = action.feature_use() {
            crate::tui::telemetry::report_feature_use(feature);
        }
        match action {
            ContextMenuAction::Recovery => {
                let has_recovery = self
                    .selected_session
                    .as_deref()
                    .and_then(|id| self.session_feed.applied_session(id))
                    .is_some_and(|row| row.recovery.is_some());
                if has_recovery {
                    self.open_restart_dialog();
                } else {
                    self.flash_status("Recovery selection is unavailable; no restart submitted");
                }
            }
            ContextMenuAction::ObserveExisting => {
                let allowed = self.selected_session.as_deref().is_some_and(|id| {
                    self.session_feed.current_observation_applied()
                        && self
                            .session_feed
                            .applied_session(id)
                            .and_then(|row| row.recovery.as_ref())
                            .is_some_and(|recovery| recovery.actions.attach)
                });
                if allowed {
                    self.exit_live_send_if_active();
                    self.view_mode = ViewMode::Structured;
                    if !self.sidebar_collapsed {
                        self.toggle_sidebar_collapsed();
                    }
                    self.flash_status(
                        "Observing existing output only; no Agent started or replaced",
                    );
                }
            }
            ContextMenuAction::RetryOperation => self.open_operation_retry_dialog(),
            ContextMenuAction::StopExisting => {
                let allowed = self.selected_session.as_deref().is_some_and(|id| {
                    self.session_feed.can_submit(id)
                        && self
                            .session_feed
                            .applied_session(id)
                            .and_then(|row| row.recovery.as_ref())
                            .is_some_and(|recovery| recovery.actions.stop)
                });
                if allowed {
                    self.view_mode = ViewMode::Structured;
                    self.stop_selected();
                } else {
                    self.flash_status("Current recovery does not offer Stop");
                }
            }
            ContextMenuAction::Rename => self.open_rename_for_selected(),
            ContextMenuAction::Delete => self.open_delete_for_selected(),
            ContextMenuAction::ToggleArchive => {
                // The right-click already moved the cursor onto the row, so the
                // toggle acts on the same session the menu was opened for.
                if let Err(e) = self.toggle_archive_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Archive not changed", &e.to_string()));
                }
            }
            ContextMenuAction::ToggleSnooze => {
                // Same cursor-on-the-clicked-row guarantee as ToggleArchive: snoozing an
                // active row opens the duration picker, unsnoozing wakes it.
                if let Err(e) = self.toggle_snooze_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Snooze not changed", &e.to_string()));
                }
            }
            ContextMenuAction::ToggleUnread => {
                // Same cursor-on-the-clicked-row guarantee as ToggleArchive.
                if let Err(e) = self.toggle_unread_at_cursor() {
                    self.info_dialog = Some(InfoDialog::new("Unread not changed", &e.to_string()));
                }
            }
            ContextMenuAction::NewSession => self.open_new_session_dialog(),
            // The right-click already moved the cursor onto the row, so reuse the "new
            // from selection" path: a session row prefills its own repo path and group, a
            // group row borrows a member's, as `'N'` does.
            ContextMenuAction::NewFromSelection => self.open_new_from_selection(),
            ContextMenuAction::SetMcpAccess(level) => {
                let result = match reach_target {
                    Some(id) => self.set_mcp_access_for(id, level),
                    None => Ok(()),
                };
                if let Err(e) = result {
                    self.info_dialog = Some(InfoDialog::new("Reach not changed", &e.to_string()));
                }
            }
            ContextMenuAction::Fork => self.open_fork_from_selection(),
            ContextMenuAction::OpenSource(_) => {
                if let Some((url, plugin_id)) = source_link {
                    if self.source_link_is_current(&url, plugin_id.as_deref()) {
                        if plugin_id.is_some() {
                            self.open_record_link(&url);
                        } else {
                            self.open_link(&url);
                        }
                    } else {
                        self.flash_status("That link is no longer available");
                    }
                }
            }
            ContextMenuAction::SwitchView => {
                self.pending_dialog_click_action = self.prompt_switch_view_for_selected();
            }
            ContextMenuAction::OpenSortPicker => self.show_sort_picker(),
            ContextMenuAction::AddProject => self.open_add_project_for_selected(),
            ContextMenuAction::OpenGroupPicker => self.show_group_picker(),
            ContextMenuAction::OpenPluginView => {
                self.activate_plugin_page(PageIntent::Live);
            }
            ContextMenuAction::RestartPluginView => self.restart_plugin_view(),
            ContextMenuAction::OpenPluginPage => self.open_plugin_page_in_browser(),
            ContextMenuAction::PluginSettings => self.open_plugin_settings_at_cursor(),
            ContextMenuAction::TogglePin => {
                // The right-click already moved the cursor onto the project header, so
                // the toggle acts on the project the menu was opened for.
                self.toggle_project_pin_at_cursor();
            }
            // The section-header actions read which synthetic section the cursor is on.
            // Empty Trash routes through a confirm; the rest act immediately.
            ContextMenuAction::EmptyTrash => self.prompt_empty_trash(),
            ContextMenuAction::RestoreAll => match self.section_at_cursor() {
                Some(SidebarSection::Trash) => self.restore_all_from_trash(),
                Some(SidebarSection::Archived) => self.unarchive_all(),
                Some(SidebarSection::Hidden) | None => {}
            },
            ContextMenuAction::ToggleHidden => {
                if let Some(target) = menu.and_then(ContextMenuDialog::into_hide_target) {
                    self.change_hidden(target);
                }
            }
            ContextMenuAction::Restore => self.restore_selected_from_trash(),
            ContextMenuAction::RetryTrash => self.retry_selected_trash(),
            ContextMenuAction::ToggleSectionCollapse => match self.section_at_cursor() {
                Some(SidebarSection::Hidden) => self.toggle_hidden_section(),
                Some(SidebarSection::Trash) => self.toggle_trashed_section(),
                Some(SidebarSection::Archived) => self.toggle_archived_section(),
                None => {}
            },
        }
    }

    /// Which synthetic section the cursor's `Item::Group` header belongs to, for the
    /// section context-menu actions the right-click has already parked the cursor on.
    pub(super) fn section_at_cursor(&self) -> Option<SidebarSection> {
        match self.flat_items.get(self.cursor) {
            Some(super::Item::Group { path, .. }) => {
                if crate::session::is_trash_section_path(path) {
                    Some(SidebarSection::Trash)
                } else if crate::session::is_archived_section_path(path) {
                    Some(SidebarSection::Archived)
                } else if crate::session::is_hidden_section_path(path) {
                    Some(SidebarSection::Hidden)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Open the new-session dialog with the same gating `'n'` applies: a "please wait"
    /// info dialog while a session is being created, the no-agents dialog when no tool is
    /// available, otherwise the full dialog. Shared by `'n'` and the empty-sidebar click.
    pub(super) fn open_new_session_dialog(&mut self) {
        if self.pick_profile_if_missing() {
            return;
        }
        self.open_new_session_dialog_with(self.dialog_tools());
    }

    /// The dialog itself, for a toolset already resolved.
    pub(super) fn open_new_session_dialog_with(&mut self, tools: crate::tmux::AvailableTools) {
        if self.creating_stub_id.is_some() {
            self.info_dialog = Some(InfoDialog::new(
                "Please Wait",
                "A session is already being created. Wait for it to finish or press Ctrl+C to cancel.",
            ));
            return;
        }
        if !tools.any_in_profiles() {
            self.show_no_agents();
            return;
        }
        // Opening `n` with a row selected is exactly where `N` (new-from-selection) would
        // have helped, so count it; past the threshold the tip earns its way into the
        // badge and a one-time pop (#2262).
        if self.selected_session.is_some() || self.selected_group.is_some() {
            self.record_new_session_with_selection();
        }
        let existing_groups: Vec<String> = self.all_group_paths();
        let current_profile = self.config_profile();
        let profiles =
            list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
        let mut dialog = NewSessionDialog::new(tools, existing_groups, &current_profile, profiles);
        dialog.set_recent_sessions(self.instances());
        self.new_dialog = Some(dialog);
    }

    /// Open the tips overlay from `crate::tips`, shared by the palette, the `?` screen
    /// and the badge. Always opens, even with nothing eligible, so an explicit "Show tips"
    /// gives an empty state rather than silence.
    pub(super) fn open_tips_dialog(&mut self) {
        crate::tui::telemetry::report_feature_use(crate::telemetry::feature_use::FeatureUse::Tips);
        let config = load_config().ok().flatten().unwrap_or_default();
        let signals = self.tip_signals(&config);
        let eligible = crate::tips::eligible(crate::tips::TipSurface::Tui, &signals);
        self.tips_dialog = Some(TipsDialog::new(
            eligible,
            config.app_state.tips_seen.clone(),
            !config.session.show_tips,
            self.strict_hotkeys,
        ));
    }

    /// Persist what the tips overlay reported on close: merge newly-seen ids into
    /// `tips_seen` and apply a "don't show tips" toggle. Merging rather than overwriting
    /// preserves seen ids for tips that aren't currently eligible.
    pub(super) fn persist_tips_outcome(&mut self, outcome: TipsOutcome) {
        if outcome.newly_seen.is_empty() && outcome.disabled.is_none() {
            return;
        }
        let newly_seen = outcome.newly_seen;
        if let Err(e) = update_app_state(|state| {
            for id in newly_seen {
                if !state.tips_seen.iter().any(|s| s == &id) {
                    state.tips_seen.push(id);
                }
            }
        }) {
            tracing::warn!(target: "tui.input", "Failed to persist tips state: {}", e);
        }
        if let Some(disabled) = outcome.disabled {
            if let Err(e) = update_config(|config| {
                config.session.show_tips = !disabled;
            }) {
                tracing::warn!(target: "tui.input", "Failed to persist tips state: {}", e);
            }
        }
        if let Ok(config) = load_config().map(|c| c.unwrap_or_default()) {
            self.tips_unseen = self.tips_unseen_count(&config);
        }
    }

    /// Bump the "opened new-session with a selection" counter that earns the
    /// new-from-selection tip (#2262), persist it, and refresh the badge.
    fn record_new_session_with_selection(&mut self) {
        if let Err(e) = update_app_state(|state| {
            state.new_session_with_selection_count =
                state.new_session_with_selection_count.saturating_add(1);
        }) {
            tracing::warn!(target: "tui.input", "Failed to persist tip signal: {}", e);
            return;
        }
        if let Ok(config) = load_config().map(|c| c.unwrap_or_default()) {
            self.tips_unseen = self.tips_unseen_count(&config);
        }
    }

    /// Record that the user has used `N`, so the tip teaching it is suppressed, a queued
    /// pop is cancelled and the badge refreshes. Idempotent.
    fn record_used_new_from_selection(&mut self) {
        // They know about N now; don't pop the tip that teaches it.
        if self.pending_tip_pop.map(|t| t.id) == Some("new-from-selection") {
            self.pending_tip_pop = None;
        }
        let already_used = load_config()
            .ok()
            .flatten()
            .is_some_and(|c| c.app_state.used_new_from_selection);
        if already_used {
            return;
        }
        if let Err(e) = update_app_state(|state| {
            state.used_new_from_selection = true;
        }) {
            tracing::warn!(target: "tui.input", "Failed to persist tip signal: {}", e);
            return;
        }
        if let Ok(config) = load_config().map(|c| c.unwrap_or_default()) {
            self.tips_unseen = self.tips_unseen_count(&config);
        }
    }

    /// Refresh on startup and the storage heartbeat, including creates in other profiles.
    pub(super) fn refresh_shortcut_bar_tip(&mut self) {
        if let Ok(Some(config)) = load_config() {
            self.tips_unseen = self.tips_unseen_count(&config);
            self.queue_shortcut_bar_tip(&config);
        }
    }

    pub(super) fn queue_shortcut_bar_tip(&mut self, config: &crate::session::Config) {
        if !config.session.show_tips || self.pending_tip_pop.is_some() {
            return;
        }
        self.pending_tip_pop = crate::tips::eligible_unseen(
            crate::tips::TipSurface::Tui,
            &config.app_state.tips_seen,
            &self.tip_signals(config),
        )
        .into_iter()
        .find(|tip| tip.id == crate::tips::SHORTCUT_BAR_TIP_ID);
    }

    /// Present without consuming a key or interrupting agent input or another action.
    pub(in crate::tui) fn try_present_shortcut_bar_tip(&mut self) -> bool {
        if !self
            .pending_tip_pop
            .is_some_and(|tip| tip.id == crate::tips::SHORTCUT_BAR_TIP_ID)
            || self.has_dialog()
            || self.is_creation_pending()
            || self.structured_preview_pending
            || self
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active())
            || self.pending_paste.is_some()
        {
            return false;
        }
        self.drain_pending_tip_pop()
    }

    /// Queue an earned tip after an action closes its dialog.
    pub(super) fn queue_earned_tip_pop(&mut self) {
        if self.pending_tip_pop.is_some() {
            return;
        }
        let config = load_config().ok().flatten().unwrap_or_default();
        if !config.session.show_tips {
            return;
        }
        let signals = self.tip_signals(&config);
        self.pending_tip_pop = crate::tips::next_earned_pop(
            crate::tips::TipSurface::Tui,
            &config.app_state.tips_seen,
            &signals,
        );
    }

    /// Arm the suggested-sessions tip at launch. Its signal comes from the
    /// daemon's suggestions snapshot, so it queues once the first one loads.
    pub(in crate::tui) fn arm_suggested_sessions_tip(&mut self) {
        self.suggested_sessions_tip_armed = true;
    }

    /// Queue the armed suggested-sessions tip when it is eligible and unseen.
    /// An ineligible one would hold the single pop slot until a key drains it,
    /// blocking the shortcut bar tip the heartbeat queues.
    pub(super) fn queue_suggested_sessions_tip(&mut self) {
        if self.suggestions_feed.providers_enabled().is_none() {
            return;
        }
        self.suggested_sessions_tip_armed = false;
        let config = load_config().ok().flatten().unwrap_or_default();
        self.tips_unseen = self.tips_unseen_count(&config);
        if self.pending_tip_pop.is_none() && config.session.show_tips {
            self.pending_tip_pop = crate::tips::eligible_unseen(
                crate::tips::TipSurface::Tui,
                &config.app_state.tips_seen,
                &self.tip_signals(&config),
            )
            .into_iter()
            .find(|tip| tip.id == crate::tips::SUGGESTED_SESSIONS_TIP_ID);
        }
    }

    /// Open the queued earned tip as a one-tip overlay, if any. Called when the home view
    /// is idle so the pop never interrupts an action. True when one opened, so the caller
    /// can treat the triggering keystroke as consumed.
    pub(super) fn drain_pending_tip_pop(&mut self) -> bool {
        let Some(tip) = self.pending_tip_pop.take() else {
            return false;
        };
        let config = load_config().ok().flatten().unwrap_or_default();
        if !config.session.show_tips
            || !crate::tips::eligible_unseen(
                crate::tips::TipSurface::Tui,
                &config.app_state.tips_seen,
                &self.tip_signals(&config),
            )
            .iter()
            .any(|eligible| eligible.id == tip.id)
        {
            return false;
        }
        if tip.id == crate::tips::SHORTCUT_BAR_TIP_ID {
            // Claim before opening so concurrent TUIs and interrupted dialogs cannot repeat it.
            match update_app_state(|state| {
                if state.tips_seen.iter().any(|seen| seen == tip.id) {
                    return false;
                }
                state.tips_seen.push(tip.id.to_owned());
                true
            }) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    tracing::warn!(target: "tui.input", %error, "Failed to persist shortcut bar tip state");
                    return false;
                }
            }
        }
        self.tips_dialog = Some(TipsDialog::new(
            vec![tip],
            config.app_state.tips_seen.clone(),
            !config.session.show_tips,
            self.strict_hotkeys,
        ));
        true
    }

    /// Open the rename dialog for the sidebar's selection (a session row, or a
    /// manual-mode group). Project and organization groups are derived, so they raise an
    /// info dialog explaining how to switch modes. No-op with nothing selected, or when
    /// the session is mid-create or mid-delete, where a rename would race the cascade.
    ///
    /// Shared by the `'r'` / `'R'` handlers and the context menu.
    pub(super) fn open_rename_for_selected(&mut self) {
        if let Some(id) = self.selected_session.clone() {
            let Some(inst) = self.get_instance(&id) else {
                return;
            };
            if matches!(inst.status, Status::Deleting | Status::Creating) {
                return;
            }
            // Rename is anchored to the selected session, so the dialog opens against
            // that session's profile, not the view-level one, which differs in
            // all-profiles mode.
            let current_profile = inst.source_profile.clone();
            let title = inst.title.clone();
            let group_path = inst.group_path.clone();
            // Capture branch context up front; a tied aoe-managed worktree
            // can opt to rename the branch alongside the directory.
            let branch_ctx = inst
                .worktree_info
                .as_ref()
                .map(|w| (w.branch.clone(), w.main_repo_path.clone()));

            let profiles =
                list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
            let existing_groups: Vec<String> = self.all_group_paths();
            let mut dialog = RenameDialog::new(
                &title,
                &group_path,
                &current_profile,
                profiles,
                existing_groups,
            );
            if self.tie_workdir_applies_for(&id) {
                if let Some((branch, main_repo)) = branch_ctx {
                    // The upstream probe is a quick `git for-each-ref`; this
                    // is a one-shot on dialog open, not a hot path.
                    let upstream =
                        crate::git::GitWorktree::new(std::path::PathBuf::from(&main_repo))
                            .ok()
                            .and_then(|g| g.branch_upstream(&branch));
                    dialog = dialog.with_worktree_branch(&branch, upstream);
                }
            }
            self.session_dialog_target = self.selected_dialog_target();
            self.group_rename_context = None;
            self.rename_dialog = Some(dialog);
        } else if let Some(group_path) = &self.selected_group {
            if let Some((title, hint)) = self.automatic_group_hint(group_path) {
                self.info_dialog = Some(InfoDialog::new(&title, &hint));
                return;
            }
            let group_path = group_path.clone();
            let current_profile = self
                .selected_group_profile
                .clone()
                .unwrap_or_else(|| self.config_profile());
            let profiles =
                list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
            // Duplicate-name validation is per-profile (rename_selected_group checks only
            // the target profile's tree), so the dialog's existing names must be scoped to
            // this group's profile; spanning all profiles would falsely block a rename
            // that only collides in another profile.
            let existing_groups: Vec<String> = self
                .group_trees
                .get(&current_profile)
                .map(|t| t.get_all_groups().iter().map(|g| g.path.clone()).collect())
                .unwrap_or_default();
            self.group_rename_context = Some(super::GroupRenameContext {
                old_path: group_path.clone(),
                old_profile: current_profile.clone(),
            });
            self.rename_dialog = Some(RenameDialog::new_for_group(
                &group_path,
                &current_profile,
                profiles,
                existing_groups,
            ));
        }
    }

    /// Open the edit-workdir-name dialog for the selected session, valid only for an
    /// aoe-managed worktree session that is not running; other cases get an info dialog.
    pub(super) fn open_worktree_name_for_selected(&mut self) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        // Tied mode (#1927) collapses naming into one Rename action, since the directory
        // follows the title, so route the standalone workdir edit to the rename dialog.
        if self.tie_workdir_applies_for(&id) {
            self.open_rename_for_selected();
            return;
        }
        let snapshot = self.get_instance(&id).map(|inst| {
            (
                inst.worktree_info.clone(),
                inst.status,
                inst.project_path.clone(),
            )
        });
        let Some((worktree_info, status, project_path)) = snapshot else {
            return;
        };
        let Some(wt) = worktree_info else {
            self.info_dialog = Some(InfoDialog::new(
                "Not a Worktree Session",
                "This session does not use a worktree, so it has no workdir name to edit.",
            ));
            return;
        };
        if !wt.managed_by_aoe {
            self.info_dialog = Some(InfoDialog::new(
                "Worktree Not Managed by AoE",
                "This worktree was attached rather than created by AoE, so its workdir name cannot be edited.",
            ));
            return;
        }
        if status.blocks_worktree_edit() {
            self.info_dialog = Some(InfoDialog::new(
                "Session Active",
                "Stop the session before editing its workdir name.",
            ));
            return;
        }
        let current_dir = std::path::Path::new(&project_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&project_path)
            .to_string();
        self.session_dialog_target = self.selected_dialog_target();
        self.worktree_name_dialog = Some(WorktreeNameDialog::new(&current_dir, &wt.branch));
    }

    /// Open the delete dialog (or a force-remove confirm, or the group delete-options
    /// dialog) for the current selection, mirroring the `'d'` / `'D'` gating: Terminal
    /// view rejects deletion with an info dialog, Creating sessions are inert,
    /// stuck-Deleting sessions get a force-remove confirm, Project and organization
    /// groups can't be deleted, and the Trash header offers to empty the trash. Shared by
    /// the keys and the context menu.
    pub(super) fn open_delete_for_selected(&mut self) {
        if self.view_mode == ViewMode::Terminal && !self.selected_is_trashed() {
            let hint = if self.strict_hotkeys {
                "Terminals cannot be deleted directly. Switch to Structured View (press Shift+T) and delete the agent session instead."
            } else {
                "Terminals cannot be deleted directly. Switch to Structured View (press 't') and delete the agent session instead."
            };
            self.info_dialog = Some(InfoDialog::new("Cannot Delete Terminal", hint));
            return;
        }
        if let Some(session_id) = &self.selected_session {
            if let Some(inst) = self.get_instance(session_id) {
                if inst.status == Status::Creating {
                    return;
                }
                if inst.status == Status::Deleting {
                    let expected_generation = self
                        .session_feed
                        .applied_session(session_id)
                        .and_then(|row| row.lifecycle_reservation.as_ref())
                        .filter(|reservation| reservation.op == LifecycleOperation::Purge)
                        .and_then(|reservation| std::num::NonZeroU64::new(reservation.generation));
                    let Some(generation) = expected_generation else {
                        self.info_dialog = Some(InfoDialog::new("Cannot Forget Purge", "No canonical purge owner is available. Wait for current runtime state and reopen this action."));
                        return;
                    };
                    let message = format!("'{}' has a pending purge. Forget this exact purge owner? Runtime cleanup will be scheduled; worktrees and branches are not cleaned up by this action.", inst.title);
                    self.pending_force_remove_session = Some((session_id.clone(), generation));
                    self.confirm_dialog = Some(ConfirmDialog::new(
                        "Force Remove",
                        &message,
                        "force_remove_session",
                    ));
                    return;
                }

                // Trash-first: with session.delete_to_trash on (the default) an untrashed
                // session moves to the trash instead of opening the permanent-delete
                // dialog. A row already in Trash falls through, so `D` there deletes
                // permanently. See #2489.
                let already_trashed = inst.is_trashed();
                // Resolve the policy from the selected session's profile, not the active
                // filter: in all-profiles view `config_profile()` can differ from the row's
                // `source_profile` and would apply the wrong retention policy. See #2489.
                let session_cfg =
                    crate::session::resolve_config_or_warn(&inst.source_profile).session;
                let delete_to_trash = session_cfg.delete_to_trash;
                if delete_to_trash && !already_trashed {
                    let sid = session_id.clone();
                    // With session.confirm_delete on (the default), guard the trash with
                    // a confirmation instead of trashing on the keystroke. The delete key
                    // accepts the dialog, so the deliberate gesture is two taps of one key
                    // while a stray keystroke is harmless; the accept path runs the same
                    // trash_session_by_id.
                    if session_cfg.confirm_delete {
                        let Some(epoch) = self.session_feed.applied_epoch().map(str::to_owned)
                        else {
                            self.flash_status("Runtime unavailable; reopen Trash controls");
                            return;
                        };
                        let message = format!("Move '{}' to the trash?", inst.title);
                        self.pending_trash_session = Some(super::TrashDialogTarget {
                            session_id: sid,
                            source_profile: inst.source_profile.clone(),
                            lifecycle_generation: inst.lifecycle_generation,
                            epoch,
                        });
                        let dialog = self
                            .confirm_by_repeating(
                                ActionId::Delete,
                                "Confirm Delete",
                                &message,
                                "trash_session",
                            )
                            .buttons("Delete", "Cancel")
                            .offering_dont_ask_again();
                        self.confirm_dialog = Some(dialog);
                        return;
                    }
                    self.trash_session_by_id(&sid);
                    return;
                }

                let config = DeleteDialogConfig {
                    worktree_branch: inst
                        .worktree_info
                        .as_ref()
                        .filter(|wt| wt.managed_by_aoe)
                        .map(|wt| wt.branch.clone())
                        .or_else(|| inst.workspace_info.as_ref().map(|w| w.branch.clone())),
                    has_sandbox: inst.sandbox_info.as_ref().is_some_and(|s| s.enabled),
                    config_path: Some(inst.repo_config_path().to_string_lossy().into_owned()),
                    is_scratch: inst.scratch,
                };

                match self.new_session_delete_dialog(inst, config) {
                    Ok(pending) => self.unified_delete_dialog = Some(pending),
                    Err(error) => {
                        self.info_dialog = Some(InfoDialog::new(
                            "Could Not Delete Session",
                            &error.to_string(),
                        ));
                    }
                }
            }
        } else if let Some(group_path) = &self.selected_group {
            if let Some((title, hint)) = self.automatic_group_hint(group_path) {
                self.info_dialog = Some(InfoDialog::new(&title, &hint));
                return;
            }
            // Scope the count to the selected group's profile: two profiles can share a
            // group path, and counting by path alone would pop the "delete N sessions"
            // dialog for an empty group whose same-named twin still has rows.
            let owning_profile = self.selected_group_profile.clone();
            let prefix = format!("{}/", group_path);
            let session_count = self
                .instances
                .values()
                .filter(|i| {
                    (i.group_path == *group_path || i.group_path.starts_with(&prefix))
                        && owning_profile
                            .as_ref()
                            .is_none_or(|p| &i.source_profile == p)
                })
                .count();

            if session_count > 0 {
                let has_managed_worktrees = self.group_has_managed_worktrees(
                    group_path,
                    &prefix,
                    owning_profile.as_deref(),
                );
                let has_containers =
                    self.group_has_containers(group_path, &prefix, owning_profile.as_deref());
                self.group_delete_options_dialog = Some(GroupDeleteOptionsDialog::new(
                    group_path.clone(),
                    session_count,
                    has_managed_worktrees,
                    has_containers,
                ));
            } else {
                let message = format!("Are you sure you want to delete group '{}'?", group_path);
                self.confirm_dialog =
                    Some(ConfirmDialog::new("Delete Group", &message, "delete_group"));
            }
        } else if matches!(self.section_at_cursor(), Some(SidebarSection::Trash)) {
            self.prompt_empty_trash();
        }
    }

    /// Route a left-click inside the session list. A single click on a session row selects it
    /// and enters live mode there, or leaves live mode when that row is already live. A second
    /// click within `DOUBLE_CLICK_THRESHOLD` activates the row as `Enter` would, so a
    /// double-click ends in live mode either way. A single click on a group row toggles its
    /// collapse and leaves live mode.
    ///
    /// Returns the action to dispatch, or `None`. The caller redraws unconditionally so the
    /// moved cursor paints before the action runs. Gated by `has_dialog()` through
    /// `resolve_row_to_index`, so clicks don't shift selection under an open modal.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<Action> {
        self.handle_click_at(std::time::Instant::now(), col, row)
    }

    /// Same as `handle_click` with a caller-supplied `now`, so unit tests can drive
    /// double-click detection without sleeping.
    pub(super) fn handle_click_at(
        &mut self,
        now: std::time::Instant,
        col: u16,
        row: u16,
    ) -> Option<Action> {
        let abs_idx = self.resolve_row_to_index(col, row)?;
        // A click in the list gives it the keys back from the suggestions pane.
        self.unfocus_suggestions();

        let item = self.flat_items[abs_idx].clone();
        let target = match &item {
            Item::Session { id, .. } => Some(id.clone()),
            Item::PluginPage { page, .. } => Some(format!("{}/{}", page.plugin_id, page.id)),
            Item::Group { .. } | Item::Suggested { .. } => None,
        };
        let is_double_click = matches!(
            &self.last_click,
            Some((prev_time, _, prev_row, prev_target))
                if *prev_row == row
                    && *prev_target == target
                    && now.duration_since(*prev_time) <= DOUBLE_CLICK_THRESHOLD
        );
        self.last_click = Some((now, col, row, target));

        if is_double_click {
            // The first click already selected the row and toggled a group, so the second
            // only activates a session; re-toggling would undo the first and flicker.
            //
            // `cursor` is re-synced to `abs_idx` before activating because anything
            // between the clicks (an arrow key, a poll-driven re-sort) can move it, and
            // `activate_selected_session()` reads `selected_session`, which tracks the
            // cursor rather than the click target.
            return match item {
                Item::Session { .. } => {
                    if self.cursor != abs_idx {
                        self.cursor = abs_idx;
                        self.update_selected();
                    }
                    self.activate_selected_session()
                }
                Item::Group { .. } => None,
                Item::Suggested { .. } => {
                    self.leave_live();
                    self.cursor = abs_idx;
                    self.update_selected();
                    self.focus_suggestions_pane();
                    None
                }
                // The first click opened the view; only a missing approval is left to open.
                Item::PluginPage { page, .. } => {
                    if page.state == TerminalPageState::NeedsApproval {
                        self.cursor = abs_idx;
                        self.update_selected();
                        self.open_plugin_manager_at_cursor();
                    }
                    None
                }
            };
        }

        match item {
            Item::Group { path, .. } => {
                self.toggle_group_collapsed(&path);
                self.leave_live();
                None
            }
            Item::Suggested { .. } => {
                self.leave_live();
                self.cursor = abs_idx;
                self.update_selected();
                None
            }
            Item::PluginPage { page, .. } => {
                // A click on the live row leaves live mode.
                let was_live = self.live_page() == Some(&PageKey::of(&page));
                self.exit_live_send_if_active();
                self.cursor = abs_idx;
                self.update_selected();
                if !was_live && page.state != TerminalPageState::NeedsApproval {
                    self.activate_plugin_page(PageIntent::Live);
                }
                None
            }
            Item::Session { id, .. } => {
                self.system_health_open = false;
                if self.cursor != abs_idx {
                    self.cursor = abs_idx;
                    self.update_selected();
                }
                // Shelved rows select without preparing a pane.
                let shelved = self
                    .get_instance(&id)
                    .is_some_and(|inst| inst.is_archived() || inst.is_trashed());
                // A structured row opens its native view only from the keyboard or a
                // double-click.
                let enter = if shelved || self.structured_view_selected(&id) {
                    None
                } else {
                    self.start_live_send()
                };
                // The keys must not stay with a Session left behind, not even while the clicked
                // one prepares. A repeated click joins that preparation, so keep it.
                if enter.is_some() {
                    self.exit_live_send_if_active();
                } else {
                    self.leave_live();
                }
                enter
            }
        }
    }

    /// A double-click on the preview pane produces the same `Action` a sidebar
    /// double-click or `Enter` would, so the gestures match. Mirrors `handle_click`'s
    /// detection but keyed to the preview rect via `last_preview_click`, and gated to a
    /// plain left press over the preview with no overlay. The previewed pane is always
    /// `selected_session`, so it activates the right row without touching `cursor`.
    /// Returns the action on the second qualifying press on the same cell within
    /// `DOUBLE_CLICK_THRESHOLD`, else `None`, recording that press's timing. Shift falls
    /// through to aoe's own preview selection, matching the mouse-forward gate.
    pub fn preview_double_click_action(
        &mut self,
        kind: crossterm::event::MouseEventKind,
        modifiers: crossterm::event::KeyModifiers,
        col: u16,
        row: u16,
    ) -> Option<Action> {
        self.preview_double_click_action_at(std::time::Instant::now(), kind, modifiers, col, row)
    }

    /// Forget the press that would have paired into a double-click, once it has been
    /// spent on something else, so clicking a link twice does not also activate the
    /// session.
    pub fn forget_preview_click(&mut self) {
        self.last_preview_click = None;
    }

    /// Record the link under `(col, row)` for the status bar. Returns whether
    /// it changed, so the caller only repaints when the answer moved.
    pub fn update_hovered_link(&mut self, col: u16, row: u16) -> bool {
        let cell = Some((col, row));
        if cell == self.hover_cell {
            return false;
        }
        // Report whether the resolved LINK moved, not the pointer: tracking a
        // pointer across one link must not repaint on every motion event.
        let before = self.hovered_link();
        self.hover_cell = cell;
        before != self.hovered_link()
    }

    /// The link the pointer is resting on, if any.
    pub(in crate::tui) fn hovered_link(&self) -> Option<String> {
        let (col, row) = self.hover_cell?;
        self.preview_link_at(col, row)
    }

    /// The link under `(col, row)`, if one is painted there this frame: an OSC 8 run the
    /// frame placed on that row, or a plain URL in the row (`crate::tui::links`).
    pub fn preview_link_at(&self, col: u16, row: u16) -> Option<String> {
        if self.has_non_live_send_overlay() {
            return None;
        }
        // `active_preview_cache` is the tmux capture while `preview_text_view` may come from
        // the transcript's geometry; resolving one against the other opens a URL from
        // another session's output. `paint_preview_links` skips the same case.
        if self.selected_is_trashed() || self.structured_transcript_painted {
            return None;
        }
        let view = self.preview_text_view;
        if !view.contains(col, row) {
            return None;
        }
        let cache = self.active_preview_cache();
        let index = view.abs_line_at_row(row);
        let line = cache.parsed_text.as_ref()?.lines.get(index)?;
        let offset = col - view.pane.x;
        crate::tui::links::link_spans_for_line(
            line,
            view.pane.width,
            cache.links_on(index),
            &self.preview_link_prefixes,
        )
        .into_iter()
        .find(|span| (span.start..span.end).contains(&offset))
        .map(|span| span.uri)
    }

    /// Same as `preview_double_click_action`, but the caller supplies `now` so
    /// unit tests can drive double-click detection deterministically.
    pub(super) fn preview_double_click_action_at(
        &mut self,
        now: std::time::Instant,
        kind: crossterm::event::MouseEventKind,
        modifiers: crossterm::event::KeyModifiers,
        col: u16,
        row: u16,
    ) -> Option<Action> {
        use crossterm::event::{MouseButton, MouseEventKind};
        if !matches!(kind, MouseEventKind::Down(MouseButton::Left)) {
            return None;
        }
        if modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
            return None;
        }
        if self.has_non_live_send_overlay() || !self.hit_preview(col, row) {
            return None;
        }
        // Match the same cell, not just the row: a sidebar row identifies an item, but a
        // preview row is a line of text, so two presses on different columns of one line
        // must not count as a double-click.
        let is_double = matches!(
            self.last_preview_click,
            Some((prev_time, prev_col, prev_row))
                if prev_col == col
                    && prev_row == row
                    && now.duration_since(prev_time) <= DOUBLE_CLICK_THRESHOLD
        );
        if is_double {
            // Reset so a triple-click doesn't immediately re-fire activation.
            self.last_preview_click = None;
            self.activate_selected_session()
        } else {
            self.last_preview_click = Some((now, col, row));
            None
        }
    }

    /// Record the mouse position from a `Moved` event so the list can hover-highlight the
    /// row under the cursor; `mouse_pos` clears when the cursor leaves `list_inner_area`.
    /// True only when the resolved hovered item changes, so the caller can skip a redraw
    /// on every mouse twitch.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        // Open overlays get hover routed first so their focus highlight tracks the mouse.
        // The sidebar's own hover state still updates underneath, so the row highlight is
        // right the instant the dialog closes.
        let mut overlay_changed = false;
        if let Some(menu) = &mut self.context_menu {
            overlay_changed |= menu.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.unified_delete_dialog {
            overlay_changed |= dialog.dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.new_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(view) = &mut self.settings_view {
            overlay_changed |= view.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.confirm_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.volume_ignores_glob_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.tips_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.update_confirm_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.snooze_duration_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.session_filter_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.no_agents_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.repo_trust_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some((dialog, _)) = &mut self.create_hook_failed {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(picker) = &mut self.tool_picker_dialog {
            overlay_changed |= picker.handle_hover(col, row);
        }
        if let Some(picker) = &mut self.plugin_link_picker_dialog {
            overlay_changed |= picker.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.group_delete_options_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.rename_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.restart_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.worktree_name_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.sandbox_login_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.mcp_login_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.new_group_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.send_message_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.profile_picker_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.projects_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.plugin_manager_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.skills_manager_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(serve) = &mut self.serve_view {
            overlay_changed |= serve.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.permission_response_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.hooks_install_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.sort_picker_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.attach_project_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.group_picker_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.project_session_picker_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(palette) = &mut self.command_palette {
            overlay_changed |= palette.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.welcome_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.info_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }
        if let Some(dialog) = &mut self.changelog_dialog {
            overlay_changed |= dialog.handle_hover(col, row);
        }

        // Footer-toolbar hover: the hovered button's shortcut drives the inverted-chip
        // highlight on the next render, recomputed against the current button rects so it
        // clears as the pointer leaves.
        let prev_footer_hover = self.footer_hover;
        self.footer_hover = crate::tui::dialogs::hit(&self.footer_buttons, col, row);
        let footer_changed = prev_footer_hover != self.footer_hover;

        let diagnostics_hovered = !self.has_non_live_send_overlay()
            && self.diagnostics_area.contains(Position::from((col, row)));
        let diagnostics_changed = diagnostics_hovered != self.diagnostics_hovered;
        self.diagnostics_hovered = diagnostics_hovered;

        // Hover is live over both the scrolling list and the pinned shelf, so a shelf row
        // highlights like a list row; `resolve_row_to_index` maps either region.
        let over_sidebar = self.list_inner_area.contains(Position::from((col, row)))
            || self.shelf_inner_area.contains(Position::from((col, row)));
        let new_pos = if over_sidebar { Some((col, row)) } else { None };
        let prev_idx = self.hovered_index();
        self.mouse_pos = new_pos;
        let new_idx = self.hovered_index();
        let hovered = self.hovered_session();
        let preview_changed =
            self.hover_preview_moved(over_sidebar, hovered, std::time::Instant::now());

        // Footer tips badge: highlight on hover like a session row, gated to no overlay
        // being open (the badge isn't clickable then), matching `handle_tips_badge_click`.
        let badge_hover = !self.has_non_live_send_overlay()
            && self
                .tips_badge_rect
                .is_some_and(|r| r.contains(Position::from((col, row))));
        let badge_changed = badge_hover != self.tips_badge_hovered;
        self.tips_badge_hovered = badge_hover;

        // Tracked under overlays too, so the highlight is right the instant one closes;
        // `render_web_link` paints it only while the link is clickable.
        let web_link_changed = self
            .web_link_hover
            .update(col, row, self.web_link_rect.as_slice())
            && self.web_link_clickable();

        overlay_changed
            || footer_changed
            || diagnostics_changed
            || badge_changed
            || web_link_changed
            || preview_changed
            || prev_idx != new_idx
    }

    /// Route a mouse-wheel-down at (col, row); see handle_scroll_up.
    pub fn handle_scroll_down(&mut self, col: u16, row: u16) -> bool {
        self.handle_scroll_down_n(col, row, 1)
    }

    pub fn handle_scroll_down_n(&mut self, col: u16, row: u16, count: usize) -> bool {
        if count == 0 {
            return false;
        }
        let count = count.clamp(1, super::PREVIEW_WHEEL_MAX_BATCH);
        let step: u16 = 3u16.saturating_mul(count as u16);
        // Settings takeover owns the wheel; see handle_scroll_up.
        if let Some(view) = &mut self.settings_view {
            let mut changed = false;
            for _ in 0..count {
                changed |= view.handle_wheel_scroll(false);
            }
            return changed;
        }
        if self.show_help {
            // HelpOverlay::render clamps this to the real max scroll.
            self.help_scroll = self.help_scroll.saturating_add(step);
            return true;
        }
        if self.system_health_open && self.hit_preview(col, row) {
            let visible_rows = crate::tui::components::diagnostics::agent_table_visible_rows(
                self.preview_area.height,
            );
            let max = self.metrics.agents.len().saturating_sub(visible_rows);
            self.system_health_scroll = self
                .system_health_scroll
                .saturating_add(usize::from(step))
                .min(max);
            return true;
        }
        // Mirror handle_scroll_up: the selection is anchored to scrollback
        // lines, so it survives the scroll and is left in place.
        if let Some(ref mut diff) = self.diff_view {
            if diff.has_modal() {
                return false;
            }
            diff.scroll_down(step);
            return true;
        }
        // See handle_scroll_up for the live-send / has_dialog reasoning.
        if self.live_send.is_some() {
            if !self.hit_preview(col, row) {
                return false;
            }
        } else {
            if self.has_dialog() {
                return false;
            }
            if self.hit_list(col, row) {
                self.move_cursor(count as i32);
                return true;
            }
            if !self.hit_preview(col, row) {
                return false;
            }
        }
        if self.suggestions_pane_shown() {
            if let Some(view) = &mut self.suggestions_view {
                return view.handle_wheel(true, col, row);
            }
            return false;
        }
        if self.preview_owner().is_none() {
            return false;
        }
        if self.selected_is_trashed() {
            return self.scroll_preview_offset(-i32::from(step));
        }
        // Mirror handle_scroll_up: a full-screen app gets the wheel
        // forwarded rather than moving the preview's capture window.
        if self.forward_wheel_to_preview(false, col, row, count) {
            self.preview_scroll_offset = 0;
            return true;
        }
        self.seed_preview_scroll_from_view();
        self.preview_click_seed = None;
        if self.preview_scroll_offset == 0 {
            if matches!(self.view_mode, ViewMode::Terminal) && self.live_send.is_none() {
                let changed = !self.preview_explicit_tail;
                self.preview_explicit_tail = true;
                return changed;
            }
            return false;
        }
        self.preview_scroll_offset = self.preview_scroll_offset.saturating_sub(step);
        self.preview_explicit_tail = self.preview_scroll_offset == 0;
        true
    }

    /// Route a bracketed paste to the active text input.
    ///
    /// Live-send wins over every dialog as long as nothing is stacked on top of it: a
    /// paste while "attached" streams to the agent's pane. Once an overlay is open over
    /// live-send, the paste goes to that overlay, exactly like the key path, or the user
    /// would watch their clipboard land in the pane behind a focused input. Text-input
    /// dialogs come next so multi-line dictation lands where the user is typing. The
    /// settings view is last: its paste handler strips newlines.
    pub fn handle_paste(&mut self, text: &str) {
        // Any paste drops a finalized preview selection, like `handle_key` does up front:
        // the highlight pins to cell coords, so once the user pastes anywhere the cells
        // underneath can change. Doing it here covers the drag-select -> right-click ->
        // paste-into-dialog sequence, which never goes through `handle_key`.
        self.clear_preview_selection();
        self.end_hover_preview();
        // The link picker has no text input and owns the keys, so a paste must
        // not open a compose dialog underneath it.
        if self.plugin_link_picker_dialog.is_some() {
            return;
        }
        if self.selected_is_trashed() {
            self.exit_live_send_if_active();
            if !self.has_non_live_send_overlay() || self.send_message_dialog.is_some() {
                return;
            }
        }
        if !self.has_non_live_send_overlay() {
            if let Some(state) = self.live_send.clone() {
                if let Some(worker) = &self.live_send_worker {
                    for key in split_paste_for_live_send(text) {
                        worker.send(key);
                    }
                }
                if let Some(id) = &state.session_id {
                    self.stamp_last_accessed(id);
                }
                return;
            }
        }
        // The session-setup dialog has no text input. Settings takes keys before it, so
        // a paste goes there when it's open.
        if self.create_hook_failed.is_some() && self.settings_view.is_none() {
            return;
        }
        // Before send_message_dialog below: with the skills manager open and its editor
        // focused, a paste falling through would open a message dialog aimed at whatever
        // session was selected before the panel opened, rendering both overlays.
        if let Some(ref mut dialog) = self.skills_manager_dialog {
            dialog.handle_paste(text);
            return;
        }
        // The welcome has no text field; a paste over it goes nowhere.
        if self.welcome_dialog.is_some() {
            return;
        }
        if let Some(ref mut dialog) = self.rename_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.worktree_name_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.sandbox_login_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.mcp_login_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.new_group_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.send_message_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(dialog) = &mut self.agent_question_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut dialog) = self.new_dialog {
            dialog.handle_paste(text);
            return;
        }
        if let Some(ref mut settings) = self.settings_view {
            settings.handle_paste(text);
            return;
        }
        if self.selected_is_trashed() {
            return;
        }

        // No dialog open: route the paste into a new compose dialog when the selected
        // session is runnable, else stash it in pending_paste for the next dialog open.
        // Losing dictation is worse than silently catching it.
        if let Some((id, title, target)) = self.resolve_send_target() {
            self.open_send_dialog_for(id, &title, target, Some(text));
            return;
        }

        // No running sessions at all (or all Creating). Stash for later;
        // the user will see the text on next 'm' / dialog open.
        match self.pending_paste.as_mut() {
            Some(buf) => buf.push_str(text),
            None => self.pending_paste = Some(text.to_string()),
        }
    }

    /// Open the restart dialog for the selected session, pre-filled with its profile and
    /// AI engine; submit restarts it, optionally migrating profile and/or swapping the
    /// engine. No-op with no selection or a mid-transition session.
    fn open_restart_dialog(&mut self) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        let Some(inst) = self.get_instance(&id) else {
            return;
        };
        if matches!(inst.status, Status::Deleting | Status::Creating) {
            return;
        }
        let recovery = self
            .session_feed
            .applied_session(&id)
            .and_then(|row| row.recovery.clone());
        if recovery.is_none() && !self.available_tools.any_in_profiles() {
            self.show_no_agents();
            return;
        }
        let controls_available =
            self.session_feed.current_observation_applied() && self.session_feed.can_submit(&id);
        let current_title = inst.title.clone();
        let current_profile = if inst.source_profile.is_empty() {
            self.active_profile
                .clone()
                .unwrap_or_else(|| "default".to_string())
        } else {
            inst.source_profile.clone()
        };
        let current_tool = inst.tool.clone();
        let current_command = inst.command.clone();
        let current_extra_args = inst.extra_args.clone();
        let profiles =
            list_profiles_for_display().unwrap_or_else(|_| vec![current_profile.clone()]);
        self.session_dialog_target = self.selected_dialog_target();
        self.restart_dialog = Some(
            RestartDialog::new(
                &current_title,
                &current_profile,
                &current_tool,
                &current_command,
                &current_extra_args,
                profiles,
                self.available_tools.clone(),
            )
            .with_recovery(recovery, controls_available),
        );
    }

    /// Try to enter live-send against the selected session. Unlike `resolve_send_target`
    /// this does not require the pane to exist: `prepare_live_send` calls
    /// `ensure_pane_ready`, which revives stopped sessions, so Tab does not silently no-op
    /// on dead-but-recoverable rows.
    ///
    /// Still a no-op on group headers, empty lists and Creating rows, and on a session
    /// that is already the live-send target, so clicking the same row twice does not
    /// re-run ensure_pane_ready or drop the live worker. A structured session in
    /// Structured view has no pane to relay into, so this opens its view instead.
    pub(super) fn start_live_send(&mut self) -> Option<Action> {
        let id = self.selected_session.clone()?;
        let inst = self.get_instance(&id)?;
        if inst.is_trashed() {
            return None;
        }
        if matches!(inst.status, Status::Creating | Status::Deleting) {
            return None;
        }
        // A structured agent has no pane to relay keystrokes into, so its live form
        // is the native view: the chord attaches the way Enter does.
        if self.structured_view_selected(&id) {
            self.exit_live_send_if_active();
            // The native view replaces whatever the preview showed, so the health
            // panel must not stay painted over the composer it focuses.
            self.system_health_open = false;
            return Some(Action::OpenStructuredView(id));
        }
        if self
            .live_send
            .as_ref()
            .is_some_and(|s| s.session_id.as_ref() == Some(&id))
        {
            return None;
        }
        // Pick the target from the pane being previewed: Structured view to the agent
        // pane, Terminal view to the paired host or container terminal so 'm'/Tab compose
        // against the shell on screen, Tool view to the named tool's pane.
        self.pending_live_send_target = match &self.view_mode {
            ViewMode::Structured => live_send::LiveSendTarget::Agent,
            ViewMode::Terminal => self.paired_terminal_target(inst),
            ViewMode::Tool(name) => live_send::LiveSendTarget::Tool(name.clone()),
        };
        Some(Action::EnterLiveSend(id))
    }

    /// Whether `id` is a structured session with the native structured view on
    /// screen, where live send has no pane to relay into.
    pub(super) fn structured_view_selected(&self, id: &str) -> bool {
        matches!(self.view_mode, ViewMode::Structured)
            && self
                .get_instance(id)
                .is_some_and(|inst| inst.is_structured())
    }

    /// The paired terminal live send reaches for `inst`: the container shell when a
    /// sandboxed session is in container mode, else the host shell.
    pub(super) fn paired_terminal_target(
        &self,
        inst: &crate::session::Instance,
    ) -> live_send::LiveSendTarget {
        if inst.is_sandboxed() && self.get_terminal_mode(&inst.id) == TerminalMode::Container {
            live_send::LiveSendTarget::ContainerTerminal
        } else {
            live_send::LiveSendTarget::Terminal
        }
    }

    /// Leader `t`: move live send between the agent and its paired terminal without
    /// leaving live mode. Re-enters through `EnterLiveSend` so a cold terminal gets the
    /// same revive path as a fresh entry; the view follows only once that succeeds.
    fn swap_live_send_target(&mut self, state: &live_send::LiveSendState) -> Option<Action> {
        let id = state.session_id.clone()?;
        let inst = self.get_instance(&id)?;
        if inst.is_trashed() {
            return None;
        }
        let target = match state.target {
            live_send::LiveSendTarget::Terminal | live_send::LiveSendTarget::ContainerTerminal => {
                live_send::LiveSendTarget::Agent
            }
            live_send::LiveSendTarget::Agent | live_send::LiveSendTarget::Tool(_) => {
                self.paired_terminal_target(inst)
            }
            live_send::LiveSendTarget::Page(_) => return None,
        };
        self.pending_live_send_target = target;
        Some(Action::EnterLiveSend(id))
    }

    /// Translate one key event in live-send mode and hand the result to
    /// the background worker. The worker owns the tmux Session and runs
    /// `send-keys` off the UI thread so a slow fork+exec never blocks
    /// the redraw loop; literal-key runs coalesce into a single tmux
    /// call so fast typing isn't N forks. Ctrl+q clears `live_send`
    /// and drops the worker (which closes its channel, exiting the
    /// thread cleanly on the next iteration).
    ///
    /// Forwarding also stops when the daemon no longer grants native interaction: the
    /// runtime that owns the pane is gone, so the keystroke has nowhere to go.
    fn handle_live_send_key(&mut self, key: KeyEvent) -> Option<Action> {
        let state = self.live_send.clone()?;
        if state
            .session_id
            .as_deref()
            .and_then(|id| self.get_instance(id))
            .is_some_and(|inst| inst.is_trashed())
        {
            self.teardown_live_send();
            return None;
        }
        if !self.session_feed.native_interaction_available() {
            self.teardown_live_send();
            return None;
        }

        // Leader menu: a prior keystroke matched the configured leader
        // (tmux-style prefix, default Ctrl+B), so this key picks a
        // live-send command instead of being forwarded. Always disarm
        // first so a stray second key can't leave the menu stuck open.
        if self.live_send_pending_leader {
            self.live_send_pending_leader = false;
            // Leader pressed twice: deliver a literal leader keystroke to
            // the agent (matches tmux `send-prefix`), so binding the
            // leader never fully steals the chord from downstream programs.
            if let Some(leader) = state.leader {
                if live_send::chord_matches(leader, key) {
                    if let live_send::LiveDispatch::Send(tmux_key) = live_send::translate(key) {
                        if let Some(worker) = &self.live_send_worker {
                            worker.send(tmux_key);
                        }
                    }
                    return None;
                }
            }
            // Command letters match only when unmodified: the leader-again passthrough
            // already claimed the modified form, and folding `Ctrl+K` / `Alt+b` into a
            // command would surprise users reaching for a chord. Shift is allowed, since
            // it just yields the uppercase code.
            let plain = !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            match key.code {
                KeyCode::Char('k') | KeyCode::Char('K') if plain => self.open_command_palette(),
                KeyCode::Char('b') | KeyCode::Char('B') if plain => self.toggle_sidebar_collapsed(),
                KeyCode::Char('q') | KeyCode::Char('Q') if plain => {
                    self.exit_live_send_and_restore_sizing(&state)
                }
                KeyCode::Char('t') | KeyCode::Char('T') if plain => {
                    return self.swap_live_send_target(&state)
                }
                KeyCode::Char('|') if plain && self.live_page().is_none() => {
                    self.toggle_split_terminal()
                }
                // Esc, or any unbound or modified key, cancels the menu without
                // forwarding: the leader already swallowed the keystroke, as tmux's
                // prefix does for unknown keys.
                _ => {}
            }
            return None;
        }

        // `handle_key` already cleared any finalized preview selection at the top, which
        // covers the PageUp/PageDown scroll keys below too.

        // Shift+PageUp / Shift+PageDown scroll the preview without forwarding, matching
        // the terminal-emulator convention where shift+page works on the outer scrollback.
        // Bare PageUp/PageDown still goes to the agent so agents that page their own UI
        // keep working.
        if let Some(id @ (ActionId::PreviewScrollUp | ActionId::PreviewScrollDown)) =
            self.live_send_action(&key)
        {
            return self.run_action(id, None);
        }

        // The exit chord is checked before drift: exiting is always safe, and a user
        // escaping a stuck live mode shouldn't hit a "session ended" dialog on the way.
        if live_send::chord_list_matches(&state.exit_chords, key) {
            self.exit_live_send_and_restore_sizing(&state);
            return None;
        }
        // Leader press: arm the live-send command menu and swallow the keystroke; the
        // next key goes to the pending-leader branch at the top. Checked after the exit
        // chord so a leader misconfigured as the exit chord still exits.
        if let Some(leader) = state.leader {
            if live_send::chord_matches(leader, key) {
                self.live_send_pending_leader = true;
                return None;
            }
        }
        if self.end_live_send_on_drift(&state) {
            return None;
        }
        // Ctrl+C here is forwarded to the agent rather than quitting aoe (the app-level
        // handler defers to live-send via `is_live_send_capturing`). Flash the footer so
        // the user learns the keystroke landed on the agent; re-armed per press (#2894).
        let is_ctrl_c =
            matches!(key.code, KeyCode::Char('c')) && key.modifiers.contains(KeyModifiers::CONTROL);
        match live_send::translate(key) {
            live_send::LiveDispatch::Ignore => {}
            live_send::LiveDispatch::Send(tmux_key) => {
                if let Some(worker) = &self.live_send_worker {
                    worker.send(tmux_key);
                }
                if is_ctrl_c {
                    self.flash_ctrl_c_hint();
                }
                if let Some(id) = &state.session_id {
                    self.stamp_last_accessed(id);
                }
            }
        }
        None
    }

    /// End live-send when a rebuild has left its target hidden by a filter, whatever
    /// changed (its status, the sort, the grouping, its group): a stopped session's terminal
    /// can outlive its agent, and keys must not reach a pane the list no longer shows. The
    /// selection is left for the caller's rebuild to settle.
    pub(super) fn end_live_send_if_hidden(&mut self) {
        let Some(state) = self.live_send.clone() else {
            return;
        };
        let id = state.session_id.as_deref();
        let instance = id.and_then(|id| self.get_instance(id));
        let page_gone = self.live_page().is_some_and(|live| {
            let is_live = |item: &Item| matches!(item, Item::PluginPage { page, .. } if PageKey::of(page) == *live);
            !self.flat_items.iter().any(is_live)
        });
        let page_message = page_gone.then_some("Live mode ended: its row is gone");
        let Some(message) = page_message.or_else(|| {
            instance.and_then(|inst| {
                if self.hidden_by_filter(inst) {
                    Some(if self.hidden_as_stopped(inst) {
                        "Live mode ended: its session is hidden (y to show)"
                    } else {
                        "Live mode ended: its session is hidden"
                    })
                } else {
                    self.session_row(&inst.id)
                        .is_none()
                        .then_some("Live mode ended: its session is under a collapsed header")
                }
            })
        }) else {
            return;
        };
        let selection = (
            self.cursor,
            self.selected_session.clone(),
            self.selected_group.clone(),
            self.selected_group_profile.clone(),
        );
        self.exit_live_send_and_restore_sizing(&state);
        (
            self.cursor,
            self.selected_session,
            self.selected_group,
            self.selected_group_profile,
        ) = selection;
        self.flash_status(message);
    }

    /// The pinned worker restores the exact windows it resized under its owner token.
    pub(super) fn exit_live_send_and_restore_sizing(&mut self, state: &live_send::LiveSendState) {
        if self.live_pinned_pane().is_none() {
            crate::tmux::Session::from_name(&state.tmux_name).reset_size_to_latest_client();
        }
        self.teardown_live_send();
    }

    /// Shared live-send teardown that touches no tmux sizing. Normal exits come through
    /// `exit_live_send_and_restore_sizing`; the lost-lock exit calls this directly,
    /// because the surface that took over has already sized the window and re-asserting
    /// `window-size latest` would stomp it.
    pub(in crate::tui) fn teardown_live_send(&mut self) {
        let live_pane = self
            .live_send
            .take()
            .map(|state| state.session_id.unwrap_or(state.tmux_name));
        self.live_send_worker = None;
        // Leave the capture worker running: the same pane is still previewed, just at the
        // idle cadence, which the render reconcile retunes.
        self.live_send_last_resize = None;
        self.live_send_resize_retry_at = None;
        // The leader menu is live-mode-only, so drop any half-entered chord. The sidebar
        // collapse is persisted home-view state, so exiting deliberately leaves it as the
        // user set it rather than force-revealing the list.
        self.live_send_pending_leader = false;
        // The Ctrl+C footer flash is live-mode-only; drop any pending window
        // so it can't linger onto the home-view footer after exit (#2894).
        self.live_send_ctrl_c_flash_until = None;
        // Live mode just owned the pane's size, so the non-live preview must re-assert its
        // geometry on the next render now that the header is visible again.
        if let Some(key) = &live_pane {
            self.clear_preview_pane_sync(key);
        }
        self.reseat_cursor_after_rebuild();
        // A live-mode highlight pins to the live-resized pane coords, and exiting reflows
        // the preview, so drop the selection rather than let it survive into a pane it no
        // longer points at.
        self.clear_preview_selection();
    }

    /// Drift established by row metadata alone; a presentation reload must not probe
    /// pane liveness or retarget an otherwise unchanged live-send session.
    fn live_send_projection_drift_reason(
        instance: Option<&crate::session::Instance>,
        state: &live_send::LiveSendState,
    ) -> Option<&'static str> {
        let Some(inst) = instance else {
            return Some("Session was deleted while live mode was active.");
        };
        let current_name = match &state.target {
            live_send::LiveSendTarget::Agent => {
                crate::tmux::Session::resolve_name(&inst.id, &inst.title)
            }
            live_send::LiveSendTarget::Terminal => {
                crate::tmux::TerminalSession::resolve_name(&inst.id, &inst.title)
            }
            live_send::LiveSendTarget::ContainerTerminal => {
                crate::tmux::ContainerTerminalSession::resolve_name(&inst.id, &inst.title)
            }
            live_send::LiveSendTarget::Tool(name) => {
                crate::tmux::ToolSession::new(&inst.id, &inst.title, name)
                    .session_name()
                    .to_string()
            }
            live_send::LiveSendTarget::Page(_) => return None,
        };
        if current_name != state.tmux_name {
            return Some("Session was renamed while live mode was active.");
        }
        None
    }

    /// `Some(reason)` when the live-send target drifted out from under us since entry:
    /// the instance row was deleted, the title was renamed and the tmux session with it
    /// (a retitle whose tmux rename did not land is not drift, since `resolve_name` still
    /// resolves onto the worker's pane), or the tmux session is gone while our row says
    /// otherwise. Presence is then probed on the target itself: an agent pane through
    /// tmux, an auxiliary or tool pane through the snapshot's presence, so a target that
    /// died without ever having opened a session is caught too.
    ///
    /// The caller shows the message verbatim, so phrase it as a user-facing sentence.
    fn live_send_drift_reason(&self, state: &live_send::LiveSendState) -> Option<&'static str> {
        // The daemon may have created the pane after this process's last scan, so a
        // cached miss is not evidence of death (the asymmetry documented on
        // `session_exists`). Confirm with a live probe; Unknown stays put.
        let pane_gone = || {
            !crate::tmux::session_exists(&state.tmux_name)
                && crate::tmux::probe_session_existence(&state.tmux_name)
                    == crate::tmux::SessionExistence::Absent
        };
        if let live_send::LiveSendTarget::Page(key) = &state.target {
            return pane_gone().then_some(key.ended());
        }
        let instance = self.get_instance(state.session_id.as_deref()?);
        if let Some(reason) = Self::live_send_projection_drift_reason(instance, state) {
            return Some(reason);
        }
        let inst = instance?;
        use crate::session::{AuxiliaryTarget, PanePresence};
        let gone = match &state.target {
            live_send::LiveSendTarget::Agent => pane_gone(),
            live_send::LiveSendTarget::Page(_) => return None,
            live_send::LiveSendTarget::Terminal => matches!(
                inst.auxiliary_presence(&AuxiliaryTarget::Host { index: 0 }),
                PanePresence::Absent | PanePresence::Dead
            ),
            live_send::LiveSendTarget::ContainerTerminal => matches!(
                inst.auxiliary_presence(&AuxiliaryTarget::Container { index: 0 }),
                PanePresence::Absent | PanePresence::Dead
            ),
            live_send::LiveSendTarget::Tool(name) => matches!(
                inst.tool_presence(name),
                PanePresence::Absent | PanePresence::Dead
            ),
        };
        if gone {
            return Some("tmux pane went away while live mode was active.");
        }
        None
    }

    /// Reconcile deletion/rename after a metadata rebuild. Runtime callers retain the
    /// full pane-presence check in end_live_send_on_drift.
    pub(super) fn end_live_send_on_projection_drift(
        &mut self,
        state: &live_send::LiveSendState,
    ) -> bool {
        let Some(reason) = state
            .session_id
            .as_deref()
            .and_then(|id| Self::live_send_projection_drift_reason(self.get_instance(id), state))
        else {
            return false;
        };
        self.exit_live_send_and_restore_sizing(state);
        self.info_dialog = Some(InfoDialog::new("Live mode ended", reason));
        true
    }

    pub(super) fn end_live_send_on_drift(&mut self, state: &live_send::LiveSendState) -> bool {
        let Some(reason) = self.live_send_drift_reason(state) else {
            return false;
        };
        self.exit_live_send_and_restore_sizing(state);
        self.info_dialog = Some(InfoDialog::new("Live mode ended", reason));
        true
    }

    /// Poll the worker's ownership and pinned-agent checks. Called each tick so
    /// losing the target or ownership ends live mode without waiting for input.
    /// True when live mode was exited.
    ///
    /// Deliberately does not restore the window's sizing: the new owner already resized
    /// the window, and `window-size latest` would stomp it.
    pub(in crate::tui) fn poll_live_send_takeover(&mut self) -> bool {
        let Some(worker) = self.live_send_worker.as_ref() else {
            return false;
        };
        let lock_lost = worker.lock_lost();
        let shell_took_over = worker.shell_took_over();
        if !lock_lost && !worker.pane_lost() && !shell_took_over {
            return false;
        }
        let Some(state) = self.live_send.clone() else {
            // Worker outlived the live-send state (already torn down some
            // other way); just drop it.
            self.live_send_worker = None;
            return false;
        };
        if !lock_lost {
            // The exiting worker restores sizing only if it still owns the window.
            self.teardown_live_send();
            self.info_dialog = Some(InfoDialog::new(
                "Live mode ended",
                if let live_send::LiveSendTarget::Page(key) = &state.target {
                    key.ended()
                } else if shell_took_over {
                    "The agent is gone. Its pane now runs a shell."
                } else {
                    "Can no longer confirm the agent in the original pane."
                },
            ));
            return true;
        }
        // A dead or renamed session also fails the worker's ownership refresh, so prefer
        // the accurate drift message over blaming a takeover that never happened.
        if self.end_live_send_on_drift(&state) {
            return true;
        }
        let owner = crate::tmux::Session::from_name(&state.tmux_name).size_owner();
        let taker =
            live_send::LiveTakeover::from_owner_id(owner.as_ref().map(|(id, _)| id.as_str()));
        self.teardown_live_send();
        self.note_live_takeover(live_send::TakenLive {
            session_id: state.session_id,
            tmux_name: state.tmux_name,
            taker,
        });
        true
    }

    /// A footer line, not a dialog: the live key takes control back. With the shortcut bar
    /// hidden that line never shows, so a flash says the same once.
    pub(super) fn note_live_takeover(&mut self, taken: live_send::TakenLive) {
        if !self.show_shortcut_bar {
            let label = taken.taker.label();
            let structured =
                (taken.session_id.as_deref()).is_some_and(|id| self.structured_view_selected(id));
            let key = if structured {
                String::new()
            } else {
                bindings::label(ActionId::Activate, self.strict_hotkeys)
            };
            self.flash_status(if key.is_empty() {
                label.to_string()
            } else {
                format!("{label}: {key} to take it back")
            });
        }
        self.live_takeover = Some(taken);
    }

    /// Open the shared permission-response dialog for the selected session.
    ///
    /// Terminal sessions send the agent's own quick-response keystrokes. AoE never parses
    /// pane content to detect the prompt: the premise is that the user has already seen
    /// the CLI's question on the pane they are looking at, which is why there is no
    /// `Status::Waiting` gate.
    ///
    /// Structured sessions have no pane to have looked at, so the dialog carries the tool
    /// name, target and destructive flag from the daemon's `pending_approvals`. The nonce
    /// is captured at open time, not re-read on the keypress, so a poll tick between open
    /// and submit cannot retarget the answer (a stale nonce 404s instead).
    fn open_permission_response_dialog(&mut self) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        let Some(inst) = self.get_instance(&id) else {
            return;
        };
        // Archived and trashed rows keep no live worker, so a cached approval is stale
        // and its resolve can only 404.
        if matches!(inst.status, Status::Creating | Status::Deleting)
            || inst.is_archived()
            || inst.is_trashed()
        {
            return;
        }
        let title = inst.title.clone();
        let tool = inst.tool.clone();
        if inst.is_structured() {
            let Some(approval) = self
                .structured_pending_approvals
                .get(&id)
                .and_then(|approvals| approvals.first())
                .cloned()
            else {
                let body = if dashboard_available() {
                    "The daemon has no pending approval for this session. If it is waiting on a question, open this Session in the Web dashboard to answer it.".to_string()
                } else {
                    format!("The daemon has no pending approval for this session. If it is waiting on a question, run `aoe acp attach {id}` to answer it.")
                };
                self.info_dialog = Some(InfoDialog::new("No Pending Approval", &body));
                return;
            };
            // A choice list is answers, not allow/deny: the generic dialog has no labels
            // to show and its Allow would answer the agent's first option. Send the user
            // where the choices are rendered.
            if approval.choice {
                let (title, body) = choice_request_dialog_for(&id, dashboard_available());
                self.info_dialog = Some(InfoDialog::new(title, &body));
                return;
            }
            self.session_dialog_target = self.selected_dialog_target();
            let dialog = match (approval.retry, approval.accepted_decision.as_deref()) {
                (true, Some(accepted)) => {
                    crate::tui::dialogs::PermissionResponseDialog::structured_retry(
                        &title,
                        &approval.tool_name,
                        &approval.target,
                        approval.destructive,
                        accepted,
                    )
                }
                _ => crate::tui::dialogs::PermissionResponseDialog::structured(
                    &title,
                    &approval.tool_name,
                    &approval.target,
                    approval.destructive,
                ),
            };
            self.permission_response_dialog = Some(dialog);
            self.pending_permission_response = Some(PermissionResponseTarget::Structured {
                session_id: id,
                nonce: approval.nonce,
            });
            return;
        }
        // Reply-enabled integrations fail closed instead of falling through to terminal keys.
        if crate::plugin::agent_integration::replies_configured(inst) {
            let Some(snapshot) = crate::plugin::agent_integration::snapshot(inst) else {
                self.info_dialog = Some(InfoDialog::new(
                    "Integration Unavailable",
                    "The approved provider report is missing, stale, or invalid. No response was sent.",
                ));
                return;
            };
            if let Some(prompt) = snapshot.prompt.clone() {
                let expected_nonce =
                    crate::plugin::agent_integration::prompt_nonce(&snapshot, &prompt);
                match prompt {
                    aoe_plugin_api::agent_integration::AgentIntegrationPrompt::Approval {
                        title: prompt_title,
                        allow_always,
                        ..
                    } => {
                        let retry = self
                            .integration_pending_approvals
                            .get(&id)
                            .and_then(|approvals| approvals.first())
                            .filter(|approval| approval.nonce == expected_nonce && approval.retry)
                            .and_then(|approval| approval.accepted_decision.as_deref());
                        self.pending_permission_response =
                            Some(PermissionResponseTarget::Integration {
                                session_id: id,
                                snapshot,
                            });
                        let dialog = match retry {
                            Some(accepted) => {
                                crate::tui::dialogs::PermissionResponseDialog::integration_retry(
                                    &title,
                                    &prompt_title,
                                    accepted,
                                )
                            }
                            None => {
                                crate::tui::dialogs::PermissionResponseDialog::integration(
                                    &title,
                                    &prompt_title,
                                    allow_always,
                                )
                            }
                        };
                        self.permission_response_dialog = Some(dialog);
                    }
                    prompt @ aoe_plugin_api::agent_integration::AgentIntegrationPrompt::Question {
                        ..
                    } => {
                        self.pending_permission_response =
                            Some(PermissionResponseTarget::Integration {
                                session_id: id,
                                snapshot,
                            });
                        self.agent_question_dialog =
                            Some(crate::tui::dialogs::AgentQuestionDialog::new(prompt));
                    }
                }
                return;
            }
            // An approved integration never falls back to provider-specific key mappings.
            self.info_dialog = Some(InfoDialog::new(
                "Integration Unavailable",
                "The approved provider report has no active prompt. No response was sent.",
            ));
            return;
        }

        if let Some(agent) = inst.reply_declaration() {
            if let Some(dialog) = agent
                .with_definition(|definition| {
                    definition.permission_response.map(|response| {
                        crate::tui::dialogs::PermissionResponseDialog::new(
                            &title,
                            response.allow_always,
                        )
                    })
                })
                .flatten()
            {
                self.session_dialog_target = self.selected_dialog_target();
                self.pending_permission_response = Some(PermissionResponseTarget::Declared {
                    session_id: id,
                    agent,
                });
                self.permission_response_dialog = Some(dialog);
                return;
            }
        }
        if inst.reply_config_unreadable() {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                super::send::UNREADABLE_REPLY_CONFIG,
            ));
            return;
        }
        // A declared pane never takes the native keys of the agent it replaced.
        let Some(response) = inst
            .quick_response_agent()
            .and_then(|a| a.permission_response)
        else {
            self.info_dialog = Some(InfoDialog::new(
                "Not Supported",
                &format!("{} doesn't support quick permission responses yet.", tool),
            ));
            return;
        };
        self.session_dialog_target = self.selected_dialog_target();
        self.pending_permission_response = Some(PermissionResponseTarget::Terminal(id));
        self.permission_response_dialog = Some(crate::tui::dialogs::PermissionResponseDialog::new(
            &title,
            response.allow_always,
        ));
    }

    /// Open the send-message dialog for the selected running session, draining
    /// pending_paste so dictation captured before a session was picked still gets used.
    /// No-op when no running session is targetable. Honors `view_mode`: in Terminal view
    /// it targets the paired terminal pane, so 'm' composes for the shell on screen.
    fn open_send_message_dialog(&mut self) {
        let Some((id, title, target)) = self.resolve_send_target() else {
            return;
        };
        let paste = self.pending_paste.take();
        self.open_send_dialog_for(id, &title, target, paste.as_deref());
    }

    fn open_operation_retry_dialog(&mut self) {
        let Some(id) = self.selected_session.as_deref() else {
            return;
        };
        let Some(expected) = self.operation_retry_expected(id).map(str::to_owned) else {
            self.flash_status("Current recovery does not offer an operation retry");
            return;
        };
        let Some(inst) = self.get_instance(id) else {
            return;
        };
        let mut dialog = crate::tui::dialogs::SendMessageDialog::new(&inst.title);
        let id = id.to_owned();
        if let Some(draft) = self.operation_retry_drafts.remove(&id) {
            dialog.handle_paste(&draft);
        }
        self.pending_message = Some(MessageIntent::RetryExisting { id, expected });
        self.pending_send_target = live_send::LiveSendTarget::Agent;
        self.send_message_dialog = Some(dialog);
    }

    /// Compose target for the current view: agent in Structured view, the paired
    /// host/container terminal in Terminal view. Tool view has no clean target (the tool
    /// owns the pane), so it falls through to Agent for the historical capture path.
    pub(super) fn current_send_target(&self) -> live_send::LiveSendTarget {
        match &self.view_mode {
            ViewMode::Structured => live_send::LiveSendTarget::Agent,
            ViewMode::Terminal => {
                if let Some(id) = self.selected_session.as_deref() {
                    if let Some(inst) = self.get_instance(id) {
                        if inst.is_sandboxed()
                            && self.get_terminal_mode(id) == TerminalMode::Container
                        {
                            return live_send::LiveSendTarget::ContainerTerminal;
                        }
                    }
                }
                live_send::LiveSendTarget::Terminal
            }
            ViewMode::Tool(_) => live_send::LiveSendTarget::Agent,
        }
    }

    /// Resolve `(id, title, target)` for an untargeted paste, 'm', or strict-mode letter
    /// capture. Agent targets keep the historical gate that the pane must already exist,
    /// so the dialog can't open against a stopped session; terminal targets relax it,
    /// since `execute_send_message` spawns the paired terminal on demand.
    fn resolve_send_target(&self) -> Option<(String, String, live_send::LiveSendTarget)> {
        let id = self.selected_session.as_ref()?;
        let inst = self.get_instance(id)?;
        if matches!(inst.status, Status::Creating | Status::Deleting) {
            return None;
        }
        if inst.is_trashed() {
            return None;
        }
        let target = self.current_send_target();
        let ready = match &target {
            live_send::LiveSendTarget::Agent => crate::tmux::Session::new(&inst.id, &inst.title)
                .map(|s| s.exists())
                .unwrap_or(false),
            live_send::LiveSendTarget::Terminal | live_send::LiveSendTarget::ContainerTerminal => {
                true
            }
            live_send::LiveSendTarget::Tool(_) => true,
            live_send::LiveSendTarget::Page(_) => false,
        };
        if !ready {
            return None;
        }
        Some((inst.id.clone(), inst.title.clone(), target))
    }

    /// Strict-mode typing guard: a bare lowercase letter outside navigation is treated as
    /// inadvertent typing and opens the compose dialog pre-filled with it. Mirrors
    /// handle_paste's delegation and fallback.
    fn capture_letter_to_compose(&mut self, c: char) {
        if self.selected_is_trashed() {
            return;
        }
        let s = c.to_string();
        if let Some(ref mut dialog) = self.send_message_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.new_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.rename_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.worktree_name_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.sandbox_login_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.mcp_login_dialog {
            dialog.handle_paste(&s);
            return;
        }
        if let Some(ref mut dialog) = self.new_group_dialog {
            dialog.handle_paste(&s);
            return;
        }

        if let Some((id, title, target)) = self.resolve_send_target() {
            self.open_send_dialog_for(id, &title, target, Some(&s));
            return;
        }

        match self.pending_paste.as_mut() {
            Some(buf) => buf.push_str(&s),
            None => self.pending_paste = Some(s),
        }
    }

    /// Re-score matches after a reload without moving the cursor.
    fn search_haystack_for(inst: &crate::session::Instance) -> String {
        format!("{} {}", inst.title, inst.project_path)
    }

    /// Rebuild `flat_items` and re-score any committed `search_matches` against the new
    /// indices. Every site that touches `self.flat_items` must go through this or
    /// `search_matches` keeps stale indices, and `n`/`N` jumps to the wrong sessions
    /// (#2676).
    pub(super) fn rebuild_flat_items(&mut self) {
        let had_matches = !self.search_matches.is_empty();
        self.refresh_flat_items();
        if !self.search_query.value().is_empty() {
            self.refresh_search_matches();
            if !had_matches && !self.search_matches.is_empty() {
                // The next `n` increments to the first restored match instead of skipping it.
                self.search_match_index = self.search_matches.len() - 1;
            }
        }
    }

    pub(super) fn refresh_search_matches(&mut self) {
        let query = self.search_query.value();
        if query.is_empty() {
            self.search_matches.clear();
            self.search_match_index = 0;
            return;
        }

        use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
        use nucleo_matcher::{Config, Matcher, Utf32Str};

        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );

        let mut scored: Vec<(usize, u16)> = Vec::new();
        let mut buf = Vec::new();

        for (idx, item) in self.flat_items.iter().enumerate() {
            let haystack = match item {
                Item::Session { id, .. } => {
                    if let Some(inst) = self.get_instance(id) {
                        Self::search_haystack_for(inst)
                    } else {
                        continue;
                    }
                }
                Item::Group { name, path, .. } => {
                    format!("{} {}", name, path)
                }
                Item::Suggested { .. } => "Suggested".to_string(),
                Item::PluginPage { page, .. } => page.title.clone(),
            };

            let haystack_utf32 = Utf32Str::new(&haystack, &mut buf);
            if let Some(score) = atom.score(haystack_utf32, &mut matcher) {
                scored.push((idx, score));
            }
        }

        scored.sort_by_key(|a| std::cmp::Reverse(a.1));
        self.search_matches = scored.into_iter().map(|(idx, _)| idx).collect();
        // Clamp match_index in case matches shrank
        if self.search_matches.is_empty() {
            self.search_match_index = 0;
        } else if self.search_match_index >= self.search_matches.len() {
            self.search_match_index = self.search_matches.len() - 1;
        }
    }

    pub(super) fn update_search(&mut self) {
        self.search_matches.clear();
        self.search_match_index = 0;

        let query = self.search_query.value();
        if query.is_empty() {
            return;
        }

        use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
        use nucleo_matcher::{Config, Matcher, Utf32Str};

        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );

        let mut scored: Vec<(usize, u16)> = Vec::new();
        let mut buf = Vec::new();

        for (idx, item) in self.flat_items.iter().enumerate() {
            let haystack = match item {
                Item::Session { id, .. } => {
                    if let Some(inst) = self.get_instance(id) {
                        Self::search_haystack_for(inst)
                    } else {
                        continue;
                    }
                }
                Item::Group { name, path, .. } => {
                    format!("{} {}", name, path)
                }
                Item::Suggested { .. } => "Suggested".to_string(),
                Item::PluginPage { page, .. } => page.title.clone(),
            };

            let haystack_utf32 = Utf32Str::new(&haystack, &mut buf);
            if let Some(score) = atom.score(haystack_utf32, &mut matcher) {
                scored.push((idx, score));
            }
        }

        scored.sort_by_key(|a| std::cmp::Reverse(a.1));
        self.search_matches = scored.into_iter().map(|(idx, _)| idx).collect();

        if let Some(&best) = self.search_matches.first() {
            self.cursor = best;
            self.update_selected();
        }
    }

    /// Ask the Daemon for the agent's companion extension offer, then carry on
    /// with the creation. An agent no plugin claims, or one the user already
    /// answered for, creates the session without a prompt.
    pub(super) fn offer_companion_extension(&mut self, data: NewSessionData) -> Option<Action> {
        if let Some(dialog) = &mut self.new_dialog {
            dialog.set_waiting_message(Some(
                "Waiting for the Daemon's companion extension offer...",
            ));
        }
        self.pending_extension_offer = Some(PendingExtensionOffer {
            result: crate::tui::companion_extension::fetch_offer(
                data.profile.clone(),
                data.path.clone(),
                data.tool.clone(),
                data.sandbox,
            ),
            data,
        });
        None
    }

    /// Send the install answer to the Daemon. The outcome lands in `tick_dialog`;
    /// a failure leaves every target as it was and does not stop the session.
    pub(super) fn install_companion_extension(
        &mut self,
        offer: &crate::daemon::AgentExtensionOffer,
        data: NewSessionData,
    ) {
        self.show_extension_waiting_message();
        self.pending_extension_decision = Some(PendingExtensionDecision {
            result: crate::tui::companion_extension::submit_decision(extension_decision(
                offer,
                &data,
                crate::daemon::AgentExtensionAction::Install,
            )),
            display_name: offer.display_name.clone(),
            is_update: offer.is_update,
            installed: true,
            data,
        });
    }

    /// Send the skip answer to the Daemon so the offer is not repeated for this agent.
    pub(super) fn record_extension_skip(
        &mut self,
        offer: &crate::daemon::AgentExtensionOffer,
        data: NewSessionData,
    ) {
        self.show_extension_waiting_message();
        self.pending_extension_decision = Some(PendingExtensionDecision {
            result: crate::tui::companion_extension::submit_decision(extension_decision(
                offer,
                &data,
                crate::daemon::AgentExtensionAction::Skip,
            )),
            display_name: offer.display_name.clone(),
            is_update: false,
            installed: false,
            data,
        });
    }

    /// Show the waiting line on the form while the Daemon saves the answer.
    fn show_extension_waiting_message(&mut self) {
        if let Some(dialog) = &mut self.new_dialog {
            dialog.set_waiting_message(Some(
                "Waiting for the Daemon to save the companion extension choice...",
            ));
        }
    }

    /// Gate sandbox creation on a one-time confirmation when the resolved config has glob
    /// `volume_ignores`: those are expanded against the workspace at create time, a
    /// snapshot that won't shadow directories a build creates later inside the container
    /// (#2045). Shown once, unless acknowledged or no glob is configured.
    pub(super) fn maybe_confirm_volume_ignores_globs(
        &mut self,
        data: NewSessionData,
    ) -> Option<Action> {
        if data.sandbox && !Self::volume_ignores_globs_acknowledged() {
            if let Some(message) = Self::volume_ignores_glob_confirm_message(&data) {
                self.volume_ignores_glob_dialog = Some(
                    crate::tui::dialogs::ConfirmDialog::new(
                        "Glob volume_ignores",
                        &message,
                        "volume_ignores_globs",
                    )
                    .neutral()
                    .offering_dont_ask_again(),
                );
                self.pending_volume_ignores_glob_data = Some(data);
                return None;
            }
        }
        self.continue_session_creation(data)
    }

    fn volume_ignores_globs_acknowledged() -> bool {
        load_config()
            .ok()
            .flatten()
            .map(|c| c.app_state.has_acknowledged_volume_ignores_globs)
            .unwrap_or(false)
    }

    fn persist_volume_ignores_globs_ack(&self) {
        if let Err(e) = update_app_state(|state| {
            state.has_acknowledged_volume_ignores_globs = true;
        }) {
            tracing::warn!(target: "tui.input", "Failed to save volume_ignores ack: {e}");
        }
    }

    /// Build the confirm message describing how this session's glob volume_ignores
    /// will expand, or `None` when there is no glob entry (nothing to confirm).
    fn volume_ignores_glob_confirm_message(data: &NewSessionData) -> Option<String> {
        let config =
            repo_config::resolve_config_with_repo(&data.profile, std::path::Path::new(&data.path))
                .ok()?;
        let expansions = crate::session::config::container_config::preview_glob_volume_ignores(
            &data.path,
            None,
            &config.sandbox.volume_ignores,
        )
        .ok()?;
        if expansions.is_empty() {
            return None;
        }
        let match_count: usize = expansions
            .iter()
            .map(|e| e.matched_container_paths.len())
            .sum();
        // Name the patterns (capped) so the user sees what will expand.
        let mut patterns: Vec<&str> = expansions.iter().map(|e| e.pattern.as_str()).collect();
        let pattern_list = if patterns.len() > 3 {
            patterns.truncate(3);
            format!("{}, ...", patterns.join(", "))
        } else {
            patterns.join(", ")
        };
        Some(format!(
            "volume_ignores globs ({}) match {} director{} in the workspace right now. Each \
             becomes an ignore mount at create time; directories a build creates later inside the \
             container are not hidden. Proceed?",
            pattern_list,
            match_count,
            if match_count == 1 { "y" } else { "ies" },
        ))
    }

    /// Continue session creation after agent hooks acknowledgment.
    /// Runs the repo hook trust check and then creates the session.
    fn continue_session_creation(&mut self, data: NewSessionData) -> Option<Action> {
        self.review_creation_trust(data, false)
    }

    /// Reviews repository trust for `data`, prompting when needed, then submits it.
    pub(super) fn review_creation_trust(
        &mut self,
        data: NewSessionData,
        skip_on_create: bool,
    ) -> Option<Action> {
        use crate::session::TrustSurface;
        self.pending_repo_trust_recovery = None;
        // A fingerprint we cannot build can only refuse.
        let (trust, fingerprint) = match creation_trust_review(&data) {
            Ok(review) => review,
            Err(e) => {
                tracing::warn!(target: "tui.input", "Failed to review repo trust: {e:#}");
                return self.create_session_with_hooks(
                    data,
                    RepoTrustDecision::Refuse,
                    skip_on_create,
                );
            }
        };

        let repo_hooks: Option<crate::session::HooksConfig> = match &trust.hooks {
            TrustSurface::Trusted(h) | TrustSurface::NeedsTrust { config: h, .. } => {
                Some(h.clone())
            }
            TrustSurface::Absent => None,
        };
        let hooks_hash = match &trust.hooks {
            TrustSurface::NeedsTrust { hash, .. } => Some(hash.clone()),
            _ => None,
        };
        let mcp_hash = match &trust.mcp {
            TrustSurface::NeedsTrust { hash, .. } => Some(hash.clone()),
            _ => None,
        };
        let mcp_servers = match &trust.mcp {
            TrustSurface::Trusted(s) | TrustSurface::NeedsTrust { config: s, .. } => s.clone(),
            TrustSurface::Absent => Vec::new(),
        };

        // Hooks to run if approved (repo hooks, else global) vs skipped: already-trusted
        // repo hooks still run, while newly-prompted ones fall back to the global set.
        let repo_root = std::path::Path::new(&trust.project_path);
        let hooks_on_trust = match &repo_hooks {
            Some(h) => repo_config::ResolvedHooks::with_repo(&data.profile, repo_root, h.clone()),
            None => repo_config::ResolvedHooks::global(&data.profile),
        };
        let hooks_on_skip = match &trust.hooks {
            TrustSurface::Trusted(h) => {
                repo_config::ResolvedHooks::with_repo(&data.profile, repo_root, h.clone())
            }
            _ => repo_config::ResolvedHooks::global(&data.profile),
        };

        if !trust.needs_prompt() {
            let decision = unprompted_trust_decision(&trust, fingerprint);
            return self.create_session_with_hooks(data, decision, skip_on_create);
        }

        use crate::tui::dialogs::RepoTrustDialog;
        let merged_hooks = repo_hooks
            .as_ref()
            .map(|h| repo_config::merge_hooks_for_display(&data.profile, h))
            .unwrap_or_default();
        self.repo_trust_dialog = Some(RepoTrustDialog::new(
            merged_hooks,
            repo_hooks.unwrap_or_default(),
            mcp_servers,
            hooks_on_trust,
            hooks_on_skip,
            hooks_hash,
            mcp_hash,
            data.path.clone(),
        ));
        self.pending_repo_trust_data = Some(data);
        self.pending_repo_trust_fingerprint = Some(fingerprint);
        self.pending_repo_trust_skip_on_create = skip_on_create;
        None
    }

    pub(super) fn cancel_repo_trust(&mut self) {
        self.repo_trust_dialog = None;
        self.pending_repo_trust_data = None;
        self.pending_repo_trust_fingerprint = None;
        self.pending_repo_trust_skip_on_create = false;
        self.pending_repo_trust_recovery = None;
    }

    /// Applies the answer to the open trust prompt. A prompt a setup-failed resubmit reopened
    /// returns to that dialog when the send is refused.
    pub(super) fn submit_repo_trust(&mut self, action: RepoTrustAction) -> Option<Action> {
        self.repo_trust_dialog = None;
        let fingerprint = self.pending_repo_trust_fingerprint.take();
        let skip_on_create = std::mem::take(&mut self.pending_repo_trust_skip_on_create);
        let recovery = self.pending_repo_trust_recovery.take();
        let data = self.pending_repo_trust_data.take()?;
        let decision = match action {
            RepoTrustAction::Trust { .. } => RepoTrustDecision::Approve(fingerprint),
            RepoTrustAction::Skip { .. } => RepoTrustDecision::Refuse,
        };
        let Some(dialog) = recovery else {
            return self.create_session_with_hooks(data, decision, skip_on_create);
        };
        let (trust_hooks, trust_review) = decision.into_request();
        let request = super::CreationRequest {
            data,
            trust_hooks,
            trust_review,
            skip_on_create,
        };
        if let Err(request) = self.submit_creation(request) {
            self.create_hook_failed = Some((dialog, *request));
        }
        None
    }

    /// Hand the trust answer to the daemon, which owns session creation: this
    /// process only submits the request and lets the runtime report the id.
    pub(super) fn create_session_with_hooks(
        &mut self,
        data: NewSessionData,
        decision: RepoTrustDecision,
        skip_on_create: bool,
    ) -> Option<Action> {
        let (trust_hooks, trust_review) = decision.into_request();
        self.request_creation(data, trust_hooks, trust_review, skip_on_create);
        None
    }

    /// A confirm the hotkey that opened it also accepts, so the deliberate gesture is two
    /// taps of one key while a stray keystroke is harmless. The key is read off the binding
    /// table so the hint can't drift from it; a chord that isn't a bare character falls
    /// back to the dialog's own y/Enter.
    pub(super) fn confirm_by_repeating(
        &self,
        opener: ActionId,
        title: &str,
        message: &str,
        action: &str,
    ) -> ConfirmDialog {
        let label = bindings::label(opener, self.strict_hotkeys);
        let mut chars = label.chars();
        let accept_char = match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        };
        let hint = match accept_char {
            Some(_) => format!("Press {label} again to confirm, Esc to cancel."),
            None => "Press y to confirm, Esc to cancel.".to_string(),
        };
        let dialog = ConfirmDialog::new(title, &format!("{message}\n{hint}"), action);
        match accept_char {
            Some(c) => dialog.confirmed_by(c),
            None => dialog,
        }
    }
}

/// The decision body for one offered extension and the creation it pauses.
fn extension_decision(
    offer: &crate::daemon::AgentExtensionOffer,
    data: &NewSessionData,
    action: crate::daemon::AgentExtensionAction,
) -> crate::daemon::AgentExtensionDecision {
    crate::daemon::AgentExtensionDecision {
        plugin_id: offer.plugin_id.clone(),
        plugin_version: offer.plugin_version.clone(),
        tool: offer.tool.clone(),
        profile: data.profile.clone(),
        path: data.path.clone(),
        targets: offer.targets.clone(),
        action,
    }
}

/// The repository trust state for `data` and the fingerprint the daemon recomputes before it
/// approves anything, so a request pins the exact state the user answered for.
pub(super) fn creation_trust_review(
    data: &NewSessionData,
) -> anyhow::Result<(
    repo_config::RepoTrust,
    crate::daemon::CreationTrustFingerprint,
)> {
    use anyhow::Context;
    let trust = repo_config::check_repo_trust(std::path::Path::new(&data.path))
        .context("checking repo trust")?;
    let config = crate::session::config::profile_config::resolve_config(&data.profile)
        .context("resolving the trust review base")?;
    let fingerprint = repo_config::creation_trust_fingerprint(&config.hooks, &trust);
    Ok((trust, fingerprint))
}

/// The answer when no prompt is needed: already-trusted repository hooks are approved so the
/// daemon runs them; otherwise nothing is approved but the fingerprint still travels.
pub(super) fn unprompted_trust_decision(
    trust: &repo_config::RepoTrust,
    fingerprint: crate::daemon::CreationTrustFingerprint,
) -> RepoTrustDecision {
    match &trust.hooks {
        crate::session::TrustSurface::Trusted(_) => RepoTrustDecision::Approve(Some(fingerprint)),
        _ => RepoTrustDecision::Unpinned(Some(fingerprint)),
    }
}

/// The user's repository-trust answer, forwarded to the daemon that owns the approval.
#[derive(Debug, Clone)]
pub(super) enum RepoTrustDecision {
    /// Approve the hooks the fingerprint pins; the daemon writes the hashes itself.
    Approve(Option<crate::daemon::CreationTrustFingerprint>),
    /// Approve nothing, so repo hooks stay gated and the global set runs.
    Refuse,
    /// No prompt was needed: no approval, but the reviewed fingerprint still travels.
    Unpinned(Option<crate::daemon::CreationTrustFingerprint>),
}

impl RepoTrustDecision {
    /// The `(trust_hooks, trust_review)` pair the daemon creation request carries.
    pub(super) fn into_request(
        self,
    ) -> (
        Option<bool>,
        Option<crate::daemon::CreationTrustFingerprint>,
    ) {
        match self {
            Self::Approve(fingerprint) => (Some(true), fingerprint),
            Self::Refuse => (Some(false), None),
            Self::Unpinned(fingerprint) => (None, fingerprint),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor_for(
        alternate_on: bool,
        mouse_tracking: bool,
        mouse_sgr: bool,
    ) -> crate::tmux::PaneCursor {
        crate::tmux::PaneCursor {
            x: 0,
            y: 0,
            visible: true,
            pane_height: 24,
            history_size: 0,
            pane_width: 80,
            alternate_on,
            mouse_tracking,
            mouse_sgr,
            mouse_all: false,
            position_reliable: true,
            composite_pane0: None,
        }
    }

    /// The live preview's text view over `pane`, showing `total_lines` captured rows
    /// scrolled `offset` rows back from the live tail.
    fn scrolled_view(
        pane: ratatui::layout::Rect,
        total_lines: usize,
        offset: u16,
    ) -> super::super::PreviewTextView {
        super::super::PreviewTextView {
            pane,
            first_line: crate::tui::components::preview::compute_scroll(
                total_lines,
                pane.height as usize,
                offset,
            ) as usize,
            total_lines,
        }
    }

    fn view_of(pane: ratatui::layout::Rect, total_lines: usize) -> super::super::PreviewTextView {
        scrolled_view(pane, total_lines, 0)
    }

    /// Forwarding needs a full-screen app: hover needs any-event tracking (1003) and is
    /// encoded like the app's reports; a tracking app gets wheel bytes; a normal-screen
    /// pane gets nothing, so the caller keeps its capture-window scroll.
    #[test]
    fn mouse_forwarding_requires_full_screen_tracking() {
        use ratatui::layout::Rect;
        let pane = Rect::new(0, 0, 80, 24);
        let view = view_of(pane, 24);
        let mut all = cursor_for(true, true, true);
        all.mouse_all = true;
        // No-button motion is 3 + 32.
        assert_eq!(
            hover_forward_bytes(&all, view, 10, 5).as_deref(),
            Some(b"\x1b[<35;11;6M".as_slice())
        );
        all.mouse_sgr = false;
        assert_eq!(
            hover_forward_bytes(&all, view, 10, 5),
            Some(vec![0x1b, b'[', b'M', 35 + 32, 11 + 32, 6 + 32])
        );
        assert_eq!(
            hover_forward_bytes(&cursor_for(true, true, true), view, 10, 5),
            None,
            "button-only tracking gets no bare motion"
        );
        let mut normal = cursor_for(false, true, true);
        normal.mouse_all = true;
        assert_eq!(hover_forward_bytes(&normal, view, 10, 5), None);

        match wheel_forward_key(&cursor_for(true, true, true), true, view, 10, 10) {
            Some(live_send::TmuxKey::HexBytes(b)) => assert_eq!(b[0], 0x1b),
            other => panic!("expected SGR HexBytes, got {other:?}"),
        }
        match wheel_forward_key(&cursor_for(true, true, false), true, view, 10, 10) {
            Some(live_send::TmuxKey::HexBytes(b)) => {
                assert_eq!(&b[..3], &[0x1b, b'[', b'M'])
            }
            other => panic!("expected legacy HexBytes, got {other:?}"),
        }
        for normal_screen in [
            cursor_for(false, false, false),
            cursor_for(false, true, true),
        ] {
            assert_eq!(wheel_forward_key(&normal_screen, true, view, 10, 10), None);
        }
    }

    #[test]
    fn choice_request_dialog_names_the_available_destination() {
        let (title, body) = choice_request_dialog_for("abc123", true);
        assert_eq!(title, "Answer in the Web dashboard");
        assert!(body.contains("Web dashboard"), "{body}");
        assert!(!body.contains("aoe acp attach"), "{body}");
        assert_eq!(
            choice_answer_hint_for("abc123", true),
            "Answer in the Web dashboard"
        );
        assert_eq!(
            choice_answer_hint_for("abc123", false),
            "`aoe acp attach abc123` to answer"
        );
        assert_eq!(
            pending_link_hint_for("abc123", false),
            "`aoe acp attach abc123` · link request pending"
        );
        assert_eq!(
            pending_question_hint_for("abc123", false, false),
            "This form needs the Web dashboard. It is unavailable here."
        );

        let (title, body) = choice_request_dialog_for("abc123", false);
        assert_eq!(title, "Answer in the option picker");
        assert!(
            body.contains("`aoe acp attach abc123`"),
            "the unavailable-Web path needs the complete attach command: {body}"
        );
        assert!(!body.contains("Web dashboard"), "{body}");
    }

    /// The fix for #2407: a full-screen pane with no mouse tracking must forward
    /// `PageUp`/`PageDown`, not arrow keys (read as cursor navigation) and not raw mouse
    /// bytes. Asserting the key variant catches a regression the preview-offset test
    /// cannot.
    #[test]
    fn wheel_forward_key_no_mouse_alt_screen_is_page_key() {
        use ratatui::layout::Rect;
        let pane = Rect::new(0, 0, 80, 24);
        let view = view_of(pane, 24);
        let cursor = cursor_for(true, false, false);
        assert_eq!(
            wheel_forward_key(&cursor, true, view, 10, 10),
            Some(live_send::TmuxKey::NamedRepeat {
                name: "PageUp".into(),
                count: WHEEL_PAGE_STEP,
            })
        );
        assert_eq!(
            wheel_forward_key(&cursor, false, view, 10, 10),
            Some(live_send::TmuxKey::NamedRepeat {
                name: "PageDown".into(),
                count: WHEEL_PAGE_STEP,
            })
        );
    }
}
