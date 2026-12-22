//! A left click in a terminal pane that doesn't have the keyboard puts it in live mode.

use crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::Position;

use super::input::mouse_target;
use super::live_send::{self, LiveSendTarget};
use super::panes::PaneIntent;
use super::plugin_pages::{PageIntent, PageKey};
use super::{HomeView, TerminalMode, ViewMode};
use crate::plugin::ui_state::TerminalPageState;
use crate::session::{LegacyToolObservation, PanePresence, Status};
use crate::tui::dialogs::InfoDialog;

/// A left press on a pane without the keyboard. Releasing it on the same cell focuses the
/// pane; moving first makes it a drag, which selects text.
pub(super) struct PanePress {
    cell: (u16, u16),
    /// Keys can move the selection while the button is down.
    session: Option<String>,
    target: LiveSendTarget,
}

/// Input typed after a click, while the Daemon confirms the clicked pane.
pub(in crate::tui) enum HeldInput {
    Key(KeyEvent),
    Paste(String),
}

/// Input for the clicked pane, and the last answer about it: a pane instance or a refusal.
#[derive(Default)]
pub(super) struct Held {
    input: Vec<HeldInput>,
    answer: Option<Option<LegacyToolObservation>>,
}

/// Whose panes the preview shows.
#[derive(PartialEq, Eq)]
pub(super) struct PreviewView {
    owner: Option<String>,
    mode: ViewMode,
    terminal: Option<TerminalMode>,
}

impl HomeView {
    /// The view the next frame draws. A snapshot or a key can change it before that frame, while
    /// the hit areas are still those of `drawn_preview`.
    pub(super) fn preview_view(&self) -> PreviewView {
        PreviewView {
            owner: self.preview_owner(),
            mode: self.view_mode.clone(),
            terminal: self
                .selected_session
                .as_deref()
                .map(|id| self.effective_terminal_mode(id)),
        }
    }

    /// The running pane at a cell, if live mode doesn't type into it yet and may.
    fn unfocused_pane_at(&self, col: u16, row: u16) -> Option<LiveSendTarget> {
        let cell = Position::from((col, row));
        if self.has_non_live_send_overlay()
            || self.system_health_open
            || self.suggestions_pane_shown()
            || !self.preview_outer_area.contains(cell)
            || self.drawn_preview.as_ref() != Some(&self.preview_view())
            || !self.session_feed.native_interaction_available()
            || self.sending_or_attaching()
        {
            return None;
        }
        let other_half = self.split_passive_view.pane.contains(cell);
        if !other_half && !self.preview_pane_area.contains(cell) {
            return None;
        }
        let target = match self.selected_session.as_deref() {
            None => {
                let page = self.plugin_page_at_cursor()?;
                let runs = page.state == TerminalPageState::Ready && page.tmux_session.is_some();
                runs.then(|| LiveSendTarget::Page(PageKey::of(page)))?
            }
            Some(id) => {
                let inst = self.get_instance(id)?;
                if inst.is_archived()
                    || inst.is_trashed()
                    || matches!(inst.status, Status::Creating | Status::Deleting)
                {
                    return None;
                }
                let target = match &self.view_mode {
                    ViewMode::Terminal if other_half => LiveSendTarget::Agent,
                    ViewMode::Structured if !other_half => LiveSendTarget::Agent,
                    ViewMode::Structured | ViewMode::Terminal => self.paired_terminal_target(inst),
                    ViewMode::Tool(name) => LiveSendTarget::Tool(name.clone()),
                };
                // An agent still coming up, or one that reported an error, can have a running pane.
                let runs = if target == LiveSendTarget::Agent {
                    !inst.is_structured()
                        && inst.agent_pane.state == PanePresence::Alive
                        && inst.status != Status::Stopped
                } else {
                    self.target_pane_is_warm(id, &target)
                };
                runs.then_some(target)?
            }
        };
        let focused = self
            .live_send
            .as_ref()
            .is_some_and(|live| live.session_id == self.selected_session && live.target == target);
        // In a window split by hand, input reaches only the first pane.
        let (cursor, view) = if other_half {
            let cache = match target {
                LiveSendTarget::Agent => &self.preview_cache,
                LiveSendTarget::ContainerTerminal => &self.container_terminal_preview_cache,
                _ => &self.terminal_preview_cache,
            };
            (cache.cursor, self.split_passive_view)
        } else {
            (self.active_preview_cursor(), self.preview_text_view)
        };
        let takes_input =
            cursor.is_none_or(|cursor| mouse_target(&cursor, view, col, row).is_some());
        (!focused && takes_input).then_some(target)
    }

    /// Whether a message or an attach waits for its pane. A click's own preparation would drop it.
    fn sending_or_attaching(&self) -> bool {
        self.pending_native_attachment
            .as_ref()
            .is_some_and(|pending| {
                matches!(pending.intent, PaneIntent::Send { .. } | PaneIntent::Attach)
            })
            || self
                .pending_plugin_page
                .as_ref()
                .is_some_and(|pending| pending.intent == PageIntent::Attach)
    }

    /// Follow the left button until its release. True for a press that may focus a pane, which
    /// the pane's program must not see.
    pub fn track_pane_press(
        &mut self,
        kind: MouseEventKind,
        modifiers: KeyModifiers,
        col: u16,
        row: u16,
    ) -> bool {
        match kind {
            MouseEventKind::Down(button) => {
                let plain = button == MouseButton::Left && modifiers.is_empty();
                self.pane_press = plain
                    .then(|| self.unfocused_pane_at(col, row))
                    .flatten()
                    .map(|target| PanePress {
                        cell: (col, row),
                        session: self.selected_session.clone(),
                        target,
                    });
                self.pane_press.is_some()
            }
            MouseEventKind::Drag(_) => {
                self.pane_press.take_if(|press| press.cell != (col, row));
                false
            }
            _ => false,
        }
    }

    /// The press was not on the pane it would focus.
    pub fn forget_pane_press(&mut self) {
        self.pane_press = None;
    }

    /// The left button came up: focus the pane it was pressed on. Returns whether to redraw.
    pub fn focus_pressed_pane(&mut self, col: u16, row: u16) -> bool {
        let Some(PanePress {
            cell,
            session,
            target,
        }) = self.pane_press.take()
        else {
            return false;
        };
        if cell != (col, row)
            || session != self.selected_session
            || self.unfocused_pane_at(col, row).as_ref() != Some(&target)
        {
            return false;
        }
        // The keys must not stay with the pane left behind while this one prepares.
        self.exit_live_send_if_active();
        if let LiveSendTarget::Page(_) = target {
            self.activate_plugin_page(PageIntent::Focus);
        } else if let Some(id) = self.selected_session.clone() {
            let size = self.live_send_boot_size();
            if let Err(error) = self.prepare_focus_target(&id, target, size) {
                self.info_dialog = Some(InfoDialog::new("Live send failed", &error.to_string()));
            }
        }
        if self.entering_live() {
            self.held_input.get_or_insert_default();
        }
        true
    }

    fn holds_input(&self) -> bool {
        self.held_input.is_some() && self.entering_live() && !self.has_non_live_send_overlay()
    }

    /// Keep a key for the clicked pane; Home would run it as a shortcut. The exit chord gives
    /// up the click instead. False when no clicked pane is being prepared.
    pub(in crate::tui) fn hold_key(&mut self, key: KeyEvent) -> bool {
        if !self.holds_input() {
            return false;
        }
        if live_send::chord_list_matches(&self.live_send_chords.exit, key) {
            self.leave_live();
        } else if let Some(held) = &mut self.held_input {
            held.input.push(HeldInput::Key(key));
        }
        true
    }

    /// The same for pasted text.
    pub(in crate::tui) fn hold_paste(&mut self, text: &str) -> bool {
        if !self.holds_input() {
            return false;
        }
        if let Some(held) = &mut self.held_input {
            held.input.push(HeldInput::Paste(text.to_owned()));
        }
        true
    }

    /// A preparation settled on `pane`, or was refused. What was typed so far is only for the
    /// clicked pane, so an opening that starts another one gets none of it, not even its end.
    pub(super) fn settle_held_input(&mut self, pane: Option<LegacyToolObservation>) {
        if let Some(held) = &mut self.held_input {
            let changed = held.answer.as_ref().is_some_and(|answer| *answer != pane);
            if pane.is_none() || changed {
                held.input.clear();
            }
            held.answer = Some(pane);
        }
    }

    /// What the clicked pane is owed once live mode has it. Input for a pane that refused is
    /// dropped.
    pub(in crate::tui) fn take_held_input(&mut self) -> Vec<HeldInput> {
        if self.entering_live() {
            return Vec::new();
        }
        let held = self.held_input.take().unwrap_or_default().input;
        if self.live_send.is_some() {
            held
        } else {
            Vec::new()
        }
    }
}
