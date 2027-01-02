//! The preview of the row under the pointer. It only observes: nothing is selected, marked
//! read, started or resized, and the selected Session's own preview state stays as it was.

use std::time::{Duration, Instant};

use ratatui::layout::Rect;

use super::preview::PreviewCache;
use super::{live_send::LiveCaptureWorker, HomeView, ViewMode};
use crate::session::{Instance, Item, PanePresence, Status};

/// Long enough that crossing the list shows nothing on the way.
const DELAY: Duration = Duration::from_millis(150);

#[derive(Default)]
pub(super) struct HoverPreview {
    /// The Session row the pointer is on. Outlives a key press, so a pointer that only rests
    /// there doesn't bring the preview back.
    over: Option<String>,
    /// When `shown` becomes `over`.
    due: Option<Instant>,
    pub(super) shown: Option<String>,
    pub(super) worker: Option<LiveCaptureWorker>,
    target: Option<String>,
    pub(super) cache: PreviewCache,
}

/// What the hovered row has to show: a pane, or why there is none.
pub(super) enum HoverBody {
    Pane(String),
    Note(&'static str, String),
}

impl HomeView {
    /// The pointer moved onto `row`, or off every row. Leaving the list brings the selected
    /// Session back at once; another row waits for [`DELAY`]. Returns whether to redraw.
    pub(super) fn hover_preview_moved(
        &mut self,
        over_list: bool,
        row: Option<String>,
        now: Instant,
    ) -> bool {
        if !over_list {
            self.hover_preview.over = None;
            return self.end_hover_preview();
        }
        if self.hover_preview.over != row {
            self.hover_preview.over = row;
            self.hover_preview.due = Some(now + DELAY);
        }
        false
    }

    /// Show the row the pointer has settled on. Returns whether to redraw.
    pub(in crate::tui) fn tick_hover_preview(&mut self, now: Instant) -> bool {
        // Scrolling or a rebuilt list puts another row under a resting pointer.
        let active = self.hover_preview.shown.is_some() || self.hover_preview.due.is_some();
        if active && self.mouse_pos.is_some() {
            let row = self.hovered_session();
            self.hover_preview_moved(true, row, now);
        }
        if self.hover_preview.due.is_none_or(|due| now < due) {
            return false;
        }
        self.hover_preview.due = None;
        let next = self
            .hover_preview
            .over
            .clone()
            .filter(|id| self.hover_preview_allowed(id));
        if next == self.hover_preview.shown {
            return false;
        }
        if next.is_none() {
            return self.drop_hover_preview();
        }
        self.hover_preview.shown = next;
        true
    }

    /// Back to the selected Session. Returns whether a hover preview was on screen.
    pub(in crate::tui) fn end_hover_preview(&mut self) -> bool {
        self.hover_preview.due = None;
        self.drop_hover_preview()
    }

    /// Like [`Self::end_hover_preview`], for a mouse press. It was not on the pane drawn next,
    /// so an earlier click there must not make it a double-click.
    pub(in crate::tui) fn press_ends_hover_preview(&mut self) -> bool {
        let ended = self.end_hover_preview();
        if ended {
            self.forget_preview_click();
        }
        ended
    }

    fn drop_hover_preview(&mut self) -> bool {
        self.stop_hover_capture();
        self.hover_preview.shown.take().is_some()
    }

    pub(super) fn stop_hover_capture(&mut self) {
        self.hover_preview.worker = None;
        self.hover_preview.target = None;
        self.hover_preview.cache = PreviewCache::default();
    }

    /// The Session row under the pointer.
    pub(super) fn hovered_session(&self) -> Option<String> {
        match self.flat_items.get(self.hovered_index()?) {
            Some(Item::Session { id, .. }) => Some(id.clone()),
            _ => None,
        }
    }

    fn hover_preview_allowed(&self, id: &str) -> bool {
        self.live_send.is_none()
            && !self.has_non_live_send_overlay()
            && !self.system_health_open
            && !self
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active())
            && self.selected_session.as_deref() != Some(id)
            && self.get_instance(id).is_some()
    }

    /// The Session to paint in place of the selected one this frame.
    pub(super) fn hover_preview_session(&mut self) -> Option<String> {
        let id = self.hover_preview.shown.clone()?;
        if self.hover_preview_allowed(&id) {
            return Some(id);
        }
        self.drop_hover_preview();
        None
    }

    pub(super) fn hover_preview_body(&self, inst: &Instance) -> HoverBody {
        use HoverBody::{Note, Pane};
        if inst.is_trashed() {
            return Note("Trash", "This session is in the Trash.".to_string());
        }
        if inst.is_archived() {
            return Note(
                "Archived",
                "This session is parked. Its agent was stopped.".to_string(),
            );
        }
        if inst.status == Status::Creating {
            return Note("Creating", "This session is being created.".to_string());
        }
        let running = match self.view_mode {
            ViewMode::Structured if inst.is_structured() => {
                let body = if super::dashboard_available() {
                    "This session runs in the Web dashboard.".to_string()
                } else {
                    format!(
                        "This session runs in a Structured view. Run `aoe acp attach {}` to open it.",
                        inst.id
                    )
                };
                return Note("Structured view", body);
            }
            ViewMode::Structured => inst.status != Status::Stopped,
            ViewMode::Terminal | ViewMode::Tool(_) => matches!(
                self.auxiliary_presence_for_view(inst),
                PanePresence::Alive | PanePresence::Dead
            ),
        };
        match self.pane_tmux_name(&inst.id) {
            Some(name) if running => Pane(name),
            _ => Note("Stopped", "Nothing is running here.".to_string()),
        }
    }

    /// Take the newest frame of the hovered pane, from a worker that never resizes it.
    pub(super) fn refresh_hover_capture(&mut self, id: &str, pane: &str, output: Rect) {
        let wake = self.preview_wake.clone();
        let hover = &mut self.hover_preview;
        if hover.target.as_deref() != Some(pane) {
            hover.cache = PreviewCache::default();
        }
        let worker = hover.worker.get_or_insert_with(|| {
            let worker = LiveCaptureWorker::spawn(wake);
            worker.set_vt_enabled(false);
            worker
        });
        if hover.target.as_deref() != Some(pane) {
            worker.set_target(pane, None);
            hover.target = Some(pane.to_owned());
        }
        worker.set_capture_lines(super::render::capture_lines_for(output.height, 0));
        if let Some(frame) = worker.take_latest() {
            if worker.frame_is_current(&frame) {
                hover.cache.store_capture(
                    frame.content,
                    id.to_owned(),
                    frame.target,
                    frame.generation,
                    (output.width, output.height),
                    frame.cursor,
                );
            }
        }
        hover.cache.ensure_parsed();
    }
}
