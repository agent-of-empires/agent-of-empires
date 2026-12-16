//! TUI dialog components

use crossterm::event::KeyCode;
use ratatui::layout::Position;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::tui::styles::Theme;

mod agent_question;
pub mod attach_project;
mod changelog;
mod cheats;
mod command_palette;
mod confirm;
mod connections;
mod context_menu;
mod create_hook_failed;
mod custom_instruction;
mod delete_options;
mod extension_install;
mod group_delete_options;
mod hooks_install;
mod info;
mod mcp_login;
mod new_group;
mod new_session;
mod no_agents;
mod option_picker;
mod permission_response;
mod plugin_manager;
mod profile_picker;
mod project_session_picker;
mod projects;
mod rename;
mod repo_trust;
mod restart;
mod sandbox_login;
mod send_message;
mod serve;
mod session_filter;
mod skills_manager;
mod snooze_duration;
mod tips;
mod tool_picker;
mod update_confirm;
mod welcome;
mod worktree_name;

pub use agent_question::AgentQuestionDialog;
pub use attach_project::AttachProjectDialog;
pub use changelog::ChangelogDialog;
pub use command_palette::{
    builtin_commands, CommandPaletteDialog, PaletteAction, PaletteCommand, PaletteGroup,
};
pub use confirm::ConfirmDialog;
pub use connections::{ConnectionsView, DaemonAttention, SkewRemedy, WebState};
pub use context_menu::{ContextMenuAction, ContextMenuDialog};
pub use create_hook_failed::{CreateHookFailedAction, CreateHookFailedDialog};
pub use custom_instruction::CustomInstructionDialog;
pub use delete_options::{DeleteDialogConfig, DeleteOptions, UnifiedDeleteDialog};
pub use extension_install::ExtensionInstallDialog;
pub use group_delete_options::{GroupDeleteAction, GroupDeleteOptions, GroupDeleteOptionsDialog};
pub use hooks_install::HooksInstallDialog;
pub use info::InfoDialog;
pub(crate) use mcp_login::{McpLoginDialog, McpLoginRequest};
pub use new_group::{NewGroupData, NewGroupDialog};
pub(crate) use new_session::project_picker_label;
pub use new_session::{remember_launch, NewSessionData, NewSessionDialog, PromptOrigin};
pub use no_agents::{NoAgentsAction, NoAgentsDialog};
pub use option_picker::{GroupPickerDialog, Pick, SortPickerDialog};
pub use permission_response::{PermissionResponseChoice, PermissionResponseDialog};
pub use plugin_manager::PluginManagerDialog;
pub use profile_picker::{ProfileEntry, ProfilePickerAction, ProfilePickerDialog};
pub use project_session_picker::ProjectSessionPickerDialog;
pub use projects::ProjectsDialog;
pub use rename::{RenameData, RenameDialog, RenameMode};
pub use repo_trust::{RepoTrustAction, RepoTrustDialog};
pub use restart::{RestartData, RestartDialog};
pub(crate) use sandbox_login::{LoginRequest, SandboxLoginDialog};
pub use send_message::SendMessageDialog;
pub use serve::{
    served_via, DashboardLaunch, ServeAction, ServeLaunchRequest, ServeStopRequest, ServeView,
};
pub(crate) use serve::{DashboardStop, ServeJobs, ServeLaunchFailure};
pub(in crate::tui) use session_filter::SessionFilterDialog;
pub use skills_manager::SkillsManagerDialog;
pub use snooze_duration::SnoozeDurationDialog;
pub use tips::{TipsDialog, TipsOutcome};
pub use tool_picker::ToolPickerDialog;
pub use update_confirm::UpdateConfirmDialog;
pub use welcome::{Surface, WelcomeDialog};
pub use worktree_name::{WorktreeNameData, WorktreeNameDialog};

#[cfg_attr(test, derive(Debug, PartialEq))]
pub enum DialogResult<T> {
    Continue,
    Cancel,
    Submit(T),
}

/// Insert pasted text into a single-line `Input`, stripping newlines so a paste cannot submit.
pub fn paste_into_input(input: &mut tui_input::Input, text: &str) {
    for ch in text.chars().filter(|c| *c != '\n' && *c != '\r') {
        input.handle(tui_input::InputRequest::InsertChar(ch));
    }
}

/// Center a dialog of given size within an area, clamping to fit.
pub fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect {
        x,
        y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

pub fn contains(area: Rect, col: u16, row: u16) -> bool {
    area.contains(Position::from((col, row)))
}

/// Index of the one-line-per-item row under `(col, row)` in `list`, if any.
pub fn row_index(list: Rect, col: u16, row: u16, len: usize) -> Option<usize> {
    let idx = contains(list, col, row).then(|| (row - list.y) as usize)?;
    (idx < len).then_some(idx)
}

/// Key of the `(key, rect)` click target under `(col, row)`, if any.
pub fn hit<K: Copy>(targets: &[(K, Rect)], col: u16, row: u16) -> Option<K> {
    targets
        .iter()
        .find(|(_, rect)| contains(*rect, col, row))
        .map(|(key, _)| *key)
}

/// The rects of `(key, rect)` click targets, for a `HoverState`.
pub fn target_rects<K>(targets: &[(K, Rect)]) -> Vec<Rect> {
    targets.iter().map(|(_, rect)| *rect).collect()
}

/// Left edge of a `width`-cell line ratatui centers in `area`. Ratatui uses
/// `area.width / 2 - width / 2`, a cell off from `(area.width - width) / 2`
/// when the parities differ.
pub fn centered_x(area: Rect, width: u16) -> u16 {
    area.x + (area.width / 2).saturating_sub(width / 2)
}

/// Rounded, accent-bordered dialog block with a bold `theme.title` title.
pub fn dialog_block<'a>(title: impl Into<Line<'a>>, theme: &Theme) -> Block<'a> {
    toned_dialog_block(title, theme.accent, theme.title)
}

/// Rounded dialog block in an explicit tone: `border` frames it, `title_fg`
/// colors the bold title. Destructive dialogs pass `theme.error`.
pub fn toned_dialog_block<'a>(
    title: impl Into<Line<'a>>,
    border: Color,
    title_fg: Color,
) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .title(title)
        .title_style(Style::default().fg(title_fg).bold())
}

/// Clear a centered `width` x `height` area, draw `block` there, and return `(dialog, inner)`.
pub fn render_dialog_frame(
    frame: &mut Frame,
    area: Rect,
    width: u16,
    height: u16,
    block: Block,
) -> (Rect, Rect) {
    let dialog = centered_rect(area, width, height);
    frame.render_widget(Clear, dialog);
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);
    (dialog, inner)
}

/// Apply Up/k, Down/j, Home and End to a list cursor. Returns whether the key was a navigation key.
pub fn navigate_list(selected: &mut usize, len: usize, code: KeyCode) -> bool {
    match code {
        KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            if *selected + 1 < len {
                *selected += 1;
            }
        }
        KeyCode::Home => *selected = 0,
        KeyCode::End => *selected = len.saturating_sub(1),
        _ => return false,
    }
    true
}

fn no_agent_error(profile: &str) -> String {
    format!("No agent is available in profile \"{profile}\".")
}

/// Next (or previous, if `backwards`) focus index among `len` elements, wrapping at both ends.
pub fn cycle_focus(current: usize, len: usize, backwards: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if backwards {
        (current + len - 1) % len
    } else {
        (current + 1) % len
    }
}

/// Next (or previous) focus index among `len` elements, stopping at both ends.
/// Left and Right use this so they walk checkboxes and buttons without wrapping.
pub fn step_focus(current: usize, len: usize, forward: bool) -> usize {
    if forward {
        (current + 1).min(len.saturating_sub(1))
    } else {
        current.saturating_sub(1)
    }
}

/// Footer hint for a dialog with checkboxes, whose focus is otherwise invisible
/// until reached. Shortened to fit `width` on a narrow terminal.
pub fn checkbox_hint(theme: &Theme, width: u16) -> Paragraph<'static> {
    let text = [
        "Tab or arrows move · Space ticks the box",
        "Tab/arrows · Space ticks",
        "Space ticks the box",
        "Space ticks",
    ]
    .into_iter()
    .find(|text| text.chars().count() <= usize::from(width))
    .unwrap_or("Space ticks");
    Paragraph::new(Span::styled(text, Style::default().fg(theme.hint).italic()))
        .alignment(Alignment::Center)
}

/// Move `selected` to the hovered row; returns whether it changed.
pub fn hover_select(selected: &mut usize, hovered: Option<usize>) -> bool {
    match hovered {
        Some(idx) if idx != *selected => {
            *selected = idx;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{cycle_focus, step_focus};

    #[test]
    fn cycle_focus_wraps_both_ways() {
        // (current, len, backwards, expected)
        for (current, len, backwards, expected) in [
            (0, 3, false, 1),
            (2, 3, false, 0),
            (0, 3, true, 2),
            (2, 3, true, 1),
            (0, 1, false, 0),
            (0, 1, true, 0),
            (0, 0, false, 0),
            (0, 0, true, 0),
        ] {
            assert_eq!(
                cycle_focus(current, len, backwards),
                expected,
                "current={current} len={len} backwards={backwards}"
            );
        }
    }

    #[test]
    fn step_focus_stops_at_both_ends() {
        // (current, len, forward, expected)
        for (current, len, forward, expected) in [
            (0, 3, true, 1),
            (2, 3, true, 2),
            (2, 3, false, 1),
            (0, 3, false, 0),
            (0, 1, true, 0),
            (0, 0, true, 0),
        ] {
            assert_eq!(
                step_focus(current, len, forward),
                expected,
                "current={current} len={len} forward={forward}"
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod test_keys {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    pub fn shift_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    pub fn ctrl_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    pub fn alt_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }
}

#[cfg(test)]
pub(crate) mod test_render {
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::prelude::*;
    use ratatui::Terminal;

    use crate::tui::styles::{load_theme, Theme};

    /// Draw once at `width` x `height` and return the buffer.
    pub fn draw(width: u16, height: u16, render: impl FnOnce(&mut Frame, &Theme)) -> Buffer {
        let theme = load_theme("empire");
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, &theme)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// The drawn rows joined by newlines, for matching text a fixed needle can't.
    pub fn text(buf: &Buffer) -> String {
        let area = buf.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Cell of the first occurrence of `needle`, for clicking what was drawn.
    /// Scans by cell, so wide glyphs earlier in the row don't skew the column.
    pub fn find(buf: &Buffer, needle: &str) -> (u16, u16) {
        let area = buf.area;
        (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .find(|&(x, y)| {
                let tail: String = (x..area.width).map(|c| buf[(c, y)].symbol()).collect();
                tail.starts_with(needle)
            })
            .unwrap_or_else(|| panic!("{needle:?} not drawn"))
    }
}
