//! Embedded (preview-pane) variant of the structured view.
//!
//! Unlike the full-screen loop in the parent module, this lives inside the home
//! screen's `App` loop, rendering into the preview pane while the session list
//! stays visible, the way live-send drives a terminal agent.
//!
//! [`EmbeddedView::next_event`] is the cancel-safe await the App's `select!`
//! races: dropping the future loses nothing.
//! [`EmbeddedView::apply_event`] runs in the winning arm's body and may do HTTP
//! work (replay rehydration, queue drains). Terminal input routes through
//! [`EmbeddedView::handle_event`], sharing the parent module's intent dispatcher
//! so keybindings cannot drift from the full-screen view.

use anyhow::Result;
use crossterm::event::Event as CrosstermEvent;
use ratatui::layout::Rect;
use ratatui::Frame;
use tokio::time::Instant;

use super::state::{StructuredViewState, ToastKind};
use super::{
    apply_reconnect, apply_ws_burst, drain_plugin_toast, handle_terminal_event, next_socket_event,
    render, set_toast, setup_view, PluginPoll, PromptDraft, SocketEvent, ViewSetup,
};
use crate::daemon::DaemonEndpoint;
use crate::tui::styles::Theme;

/// One event surfaced by [`EmbeddedView::next_event`], applied by
/// [`EmbeddedView::apply_event`]. The two-phase shape exists for
/// cancellation safety; see the module docs.
pub enum EmbeddedEvent {
    Socket(SocketEvent),
    Plugin(PluginPoll),
    SessionInfo(super::ViewSideInfo),
}

const RETAINED_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

struct RetainedTextCache {
    width: u16,
    theme: Theme,
    roots: Option<crate::acp::session_paths::SessionPathRoots>,
    message_day: Option<(jiff::tz::TimeZone, jiff::civil::Date)>,
    text: ratatui::text::Text<'static>,
}

/// Retained transcript reader. No WebSocket, composer dispatcher, or worker setup.
pub struct RetainedView {
    session_id: String,
    source_profile: String,
    generation: u64,
    session_info: crate::acp::session_paths::SessionViewInfo,
    rediscover: bool,
    state: Option<StructuredViewState>,
    unfinished_outputs: Vec<crate::acp::transcript::UnfinishedToolOutput>,
    text_cache: Option<RetainedTextCache>,
    paint_revision: Option<u64>,
    load: Option<tokio::task::JoinHandle<()>>,
    /// A changed transcript, with the daemon's message time setting when it was read.
    result: tokio::sync::oneshot::Receiver<
        Result<Option<(crate::acp::client::http::RetainedReplay, Option<bool>)>, String>,
    >,
    known_highest: Option<u64>,
    known_identity: Option<String>,
    known_coverage: Vec<(u64, u64)>,
    known_incomplete: bool,
    next_read: Instant,
    message: String,
    /// The daemon's message time setting, read once with the first transcript, so a
    /// reconnect never moves times under a reader.
    show_message_times: Option<bool>,
}

impl RetainedView {
    pub fn new(endpoint: Option<DaemonEndpoint>, inst: &crate::session::Instance) -> Self {
        let (_, result) = tokio::sync::oneshot::channel();
        let now = Instant::now();
        let mut view = Self {
            session_id: inst.id.clone(),
            source_profile: inst.source_profile.clone(),
            generation: inst.lifecycle_generation,
            session_info: crate::acp::session_paths::SessionViewInfo {
                title: inst.title.clone(),
                tool: inst.tool.clone(),
                acp_agent: inst.agent_name.clone().filter(|name| !name.is_empty()),
                paths: crate::acp::session_paths::SessionPathRoots {
                    id: inst.id.clone(),
                    project_path: inst
                        .pre_trash_project_path
                        .clone()
                        .unwrap_or_else(|| inst.project_path.clone()),
                    main_repo_path: inst
                        .worktree_info
                        .as_ref()
                        .map(|info| info.main_repo_path.clone()),
                    workspace_repos: inst
                        .workspace_info
                        .iter()
                        .flat_map(|info| &info.repos)
                        .map(|repo| crate::acp::session_paths::WorkspaceRepoRoot {
                            name: repo.name.clone(),
                            source_path: repo.source_path.clone(),
                        })
                        .collect(),
                },
            },
            rediscover: true,
            state: None,
            unfinished_outputs: Vec::new(),
            text_cache: None,
            paint_revision: None,
            load: None,
            result,
            known_highest: None,
            known_identity: None,
            known_coverage: Vec::new(),
            known_incomplete: false,
            next_read: now,
            message: "Daemon unavailable; retained transcript could not be read.".into(),
            show_message_times: None,
        };
        let Some(endpoint) = endpoint else {
            return view;
        };
        if let Err(error) = view.connect(endpoint) {
            view.message = format!("Transcript read failed: {error}");
            return view;
        }
        view.message = "Loading retained ACP transcript…".into();
        view.start_read();
        view
    }

    fn connect(&mut self, endpoint: DaemonEndpoint) -> Result<()> {
        let http = crate::acp::client::HttpClient::new(endpoint.clone())?;
        if let Some(state) = self.state.as_mut() {
            state.endpoint = endpoint;
            state.http = http;
        } else {
            let mut state = StructuredViewState::new(self.session_id.clone(), endpoint, http, None);
            super::apply_session_info(&mut state, self.session_info.clone());
            self.state = Some(state);
        }
        self.known_highest = None;
        self.known_identity = None;
        self.rediscover = false;
        Ok(())
    }

    fn start_read(&mut self) -> bool {
        self.next_read = Instant::now() + RETAINED_REFRESH_INTERVAL;
        if self.rediscover {
            let connected = crate::acp::client::discover()
                .map_err(anyhow::Error::from)
                .and_then(|endpoint| self.connect(endpoint));
            if let Err(error) = connected {
                let message = format!("Transcript read failed: {error}");
                let changed = self.message != message;
                self.message = message;
                return changed;
            }
        }
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        let http = state.http.clone();
        let id = self.session_id.clone();
        let known_identity = self.known_identity.clone();
        let read_times = self.show_message_times.is_none();
        let (tx, result) = tokio::sync::oneshot::channel();
        self.result = result;
        self.load = Some(tokio::spawn(async move {
            let read = async {
                if let Some(identity) = known_identity {
                    if http
                        .replay_retained_page(&id, u64::MAX, 1, None)
                        .await?
                        .history_identity
                        .as_deref()
                        == Some(identity.as_str())
                    {
                        return Ok(None);
                    }
                }
                let times = async {
                    if !read_times {
                        return None;
                    }
                    Some(http.show_message_times().await.unwrap_or_else(|e| {
                        tracing::warn!(target: "acp.tui", "message time setting fetch failed; times stay hidden: {e}");
                        false
                    }))
                };
                let (replay, show_times) = tokio::join!(http.replay_retained_paged(&id, 1000), times);
                Ok(Some((replay?, show_times)))
            }
            .await
            .map_err(|error: crate::acp::client::HttpError| error.to_string());
            _ = tx.send(read);
        }));
        false
    }

    pub fn matches(&self, inst: &crate::session::Instance) -> bool {
        inst.is_trashed()
            && self.session_id == inst.id
            && self.source_profile == inst.source_profile
            && self.generation == inst.lifecycle_generation
    }

    pub(crate) fn paint_token(&self) -> Option<u64> {
        self.paint_revision
    }

    pub(crate) fn matches_paint(&self, revision: u64) -> bool {
        self.paint_revision == Some(revision)
    }

    pub fn tick(&mut self) -> bool {
        let changed = self.tick_update();
        if changed {
            self.paint_revision = None;
        }
        changed
    }

    fn tick_update(&mut self) -> bool {
        if self.load.is_none() {
            if Instant::now() >= self.next_read {
                return self.start_read();
            }
            return false;
        }
        let result = match self.result.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return false,
            Err(error) => Err(error.to_string()),
        };
        self.load = None;
        let now = Instant::now();
        self.next_read = now + RETAINED_REFRESH_INTERVAL;
        match result {
            Ok(Some((replay, show_times))) => {
                if show_times.is_some() {
                    self.show_message_times = show_times;
                }
                let changed = self.known_identity.as_deref()
                    != Some(replay.history_identity.as_str())
                    || self.known_highest != Some(replay.highest_seq)
                    || self.known_coverage != replay.coverage
                    || self.known_incomplete != replay.incomplete;
                self.known_highest = Some(replay.highest_seq);
                self.known_identity = Some(replay.history_identity);
                self.known_coverage = replay.coverage;
                self.known_incomplete = replay.incomplete;
                if !changed {
                    return false;
                }
                self.text_cache = None;
                let snapshot = replay.transcript;
                let lost = replay.incomplete;
                self.message = if snapshot.rows.is_empty() && snapshot.unfinished_outputs.is_empty()
                {
                    "No readable retained ACP content. Native history is not available through this reader; destroyed tmux scrollback cannot be recovered.".into()
                } else {
                    "Retained ACP transcript · scroll to read · drag to copy".into()
                };
                if lost {
                    self.message = format!(
                        "Retained ACP history is incomplete; some events are unavailable. {}",
                        self.message,
                    );
                }
                if let Some(state) = self.state.as_mut() {
                    state.set_message_times(self.show_message_times == Some(true));
                    state.transcript.set_rows(snapshot.rows);
                }
                self.unfinished_outputs = snapshot.unfinished_outputs;
            }
            Ok(None) => return false,
            Err(error) => {
                self.known_highest = None;
                self.known_identity = None;
                self.rediscover = true;
                let message = format!("Transcript read failed: {error}");
                let changed = self.message != message;
                self.message = message;
                return changed;
            }
        }
        true
    }

    fn prepare_text(&mut self, width: u16, theme: &Theme) -> bool {
        let roots = self
            .state
            .as_ref()
            .and_then(|state| state.path_roots.as_ref());
        let message_day = self.state.as_ref().and_then(render::message_day);
        if self.text_cache.as_ref().is_some_and(|cache| {
            cache.width == width
                && &cache.theme == theme
                && cache.roots.as_ref() == roots
                && cache.message_day == message_day
        }) {
            return false;
        }
        let text = self
            .state
            .as_ref()
            .filter(|state| {
                !state.transcript.rows().is_empty() || !self.unfinished_outputs.is_empty()
            })
            .map_or_else(Default::default, |state| {
                render::wrapped_transcript(
                    state,
                    theme,
                    width,
                    render::ToolOutputMode::Retained(&self.unfinished_outputs),
                )
            });
        self.text_cache = Some(RetainedTextCache {
            width,
            theme: theme.clone(),
            roots: roots.cloned(),
            message_day,
            text,
        });
        true
    }

    pub fn rendered_text(&self, width: u16) -> Option<&ratatui::text::Text<'static>> {
        self.text_cache
            .as_ref()
            .filter(|cache| cache.width == width)
            .map(|cache| &cache.text)
    }

    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        offset: usize,
        focused: bool,
    ) -> (render::TranscriptGeometry, bool) {
        use ratatui::{style::Style, widgets::Paragraph};
        self.paint_revision = None;
        let mut status = Vec::new();
        render::wrap_line_into(
            ratatui::text::Line::from(self.message.clone()),
            area.width,
            &mut status,
        );
        let status_rows = status.len().min(u16::MAX as usize) as u16;
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Length(1),
            ratatui::layout::Constraint::Length(status_rows),
            ratatui::layout::Constraint::Min(0),
        ])
        .split(area);
        frame.render_widget(
            Paragraph::new(if focused {
                "Trash · read-only · Esc: sessions"
            } else {
                "Trash · read-only · Enter: read"
            })
            .style(Style::default().fg(theme.hint)),
            chunks[0],
        );
        frame.render_widget(
            Paragraph::new(status).style(Style::default().fg(theme.text)),
            chunks[1],
        );
        let text_area = chunks[2];
        if text_area.is_empty() {
            return (
                render::TranscriptGeometry {
                    text_area,
                    first_line: 0,
                    total_lines: 0,
                },
                false,
            );
        }
        let changed = self.prepare_text(text_area.width, theme);
        let text = self.rendered_text(text_area.width).unwrap();
        let total = text.lines.len();
        let max = total.saturating_sub(text_area.height as usize);
        let first = max.saturating_sub(offset);
        frame.buffer_mut().set_style(text_area, text.style);
        for (row, line) in text.lines[first..]
            .iter()
            .take(text_area.height as usize)
            .enumerate()
        {
            // Buffer advances spans with CellWidth, matching wrapping and selection.
            frame.buffer_mut().set_line(
                text_area.x,
                text_area.y.saturating_add(row as u16),
                line,
                text_area.width,
            );
        }
        self.paint_revision = Some(crate::tui::terminal_output::next_interaction_revision());
        (
            render::TranscriptGeometry {
                text_area,
                first_line: first,
                total_lines: total,
            },
            changed,
        )
    }
}

impl Drop for RetainedView {
    fn drop(&mut self) {
        if let Some(load) = self.load.take() {
            load.abort();
        }
    }
}
pub struct EmbeddedView {
    state: StructuredViewState,
    toast_deadline: Option<Instant>,
    plugin_rx: tokio::sync::mpsc::Receiver<PluginPoll>,
    session_info_rx: tokio::sync::mpsc::Receiver<super::ViewSideInfo>,
    /// Preview vs. interactive. A view streams into the preview pane as soon as
    /// its session is selected, but the keyboard routes to it only once activated
    /// (Enter), the preview-then-enter model terminal sessions use.
    active: bool,
}

impl EmbeddedView {
    pub(crate) fn interaction_revision(&self) -> u64 {
        self.state.interaction_revision
    }

    pub(in crate::tui) fn burst_composer_revision(&mut self) -> Option<u64> {
        self.state.reconcile_interaction_authority();
        (self.active
            && self.state.focus == super::input::Focus::Composer
            && self.state.choice.is_none()
            && self.state.transcript.pending_approvals.is_empty()
            && self.state.transcript.pending_elicitations.is_empty())
        .then_some(self.state.interaction_revision)
    }

    pub(in crate::tui) fn interaction_presented(&self) -> bool {
        self.state.interaction_presented()
    }

    pub(crate) fn confirm_presentation(&mut self, revision: u64) -> bool {
        self.state.confirm_presentation(revision)
    }

    pub(crate) fn invalidate_presentation(&mut self) {
        self.state.presentation_ready = false;
    }

    /// Connect to `session_id` on an already-located daemon: hydrate the
    /// transcript, open the WebSocket, spawn the side-channel tasks. Startup
    /// errors surface as a toast. Starts in preview (inactive) state.
    pub async fn connect(endpoint: DaemonEndpoint, session_id: &str) -> Result<Self> {
        let ViewSetup {
            state,
            startup_toast,
            plugin_rx,
            session_info_rx,
        } = setup_view(endpoint, session_id).await?;
        let mut view = Self {
            state,
            toast_deadline: None,
            plugin_rx,
            session_info_rx,
            active: false,
        };
        if let Some(text) = startup_toast {
            set_toast(
                &mut view.state,
                &mut view.toast_deadline,
                text,
                ToastKind::Error,
            );
        }
        // A question already pending in the replay presents its menu now.
        super::auto_present_elicitation(&mut view.state, &mut view.toast_deadline);
        Ok(view)
    }

    pub(crate) fn can_submit_prompt_intent(&self) -> bool {
        self.state.can_submit_prompt_intent()
    }

    /// Mounted fixture with controlled HTTP and caller-fed WebSocket messages.
    /// No automatic connection, worker startup or side-channel tasks.
    #[cfg(test)]
    pub(crate) fn for_test(session_id: &str, endpoint: Option<DaemonEndpoint>) -> Self {
        let mut view = Self::offline_for_test(session_id, endpoint);
        view.state.mark_native_ready_for_test();
        view
    }

    #[cfg(test)]
    pub(crate) fn offline_for_test(session_id: &str, endpoint: Option<DaemonEndpoint>) -> Self {
        let endpoint = endpoint.unwrap_or_else(|| {
            crate::daemon::DaemonEndpoint::new(
                "http://127.0.0.1:1".into(),
                None,
                crate::daemon::Source::Env,
            )
        });
        let http =
            crate::acp::client::HttpClient::new(endpoint.clone()).expect("test endpoint client");
        Self::over(StructuredViewState::new(
            session_id.into(),
            endpoint,
            http,
            None,
        ))
    }

    #[cfg(test)]
    pub(super) fn over(state: StructuredViewState) -> Self {
        Self {
            state,
            toast_deadline: None,
            plugin_rx: tokio::sync::mpsc::channel(1).1,
            session_info_rx: tokio::sync::mpsc::channel(1).1,
            active: false,
        }
    }

    #[cfg(test)]
    pub(super) fn state(&self) -> &StructuredViewState {
        &self.state
    }

    /// Toast the view is showing, for the paste handoff's submit assertion.
    #[cfg(test)]
    pub(crate) fn toast_text(&self) -> Option<&str> {
        self.state.toast.as_ref().map(|toast| toast.text.as_str())
    }

    /// Offer these slash commands to the composer, so a pasted `/` query opens
    /// the picker the replay has to get past.
    #[cfg(test)]
    pub(crate) fn offer_commands_for_test(&mut self, names: &[&str]) {
        self.state.transcript.available_commands = names
            .iter()
            .map(|name| crate::acp::state::AvailableCommand {
                name: (*name).to_string(),
                description: String::new(),
                accepts_input: false,
                input_hint: None,
            })
            .collect();
    }

    /// Prompts the daemon took from this view. The paste drain advances its
    /// replay only when this grows, so a rejected prompt is not counted as sent.
    pub(crate) fn accepted_submits(&self) -> u64 {
        self.state.accepted_submits
    }

    /// True when the last submit was refused and its text restored to the
    /// composer.
    pub(crate) fn last_submit_rejected(&self) -> bool {
        self.state.submit_rejected
    }

    /// Prompts this view submitted, in order: test read for the paste-drain
    /// handoff's Enter boundary.
    #[cfg(test)]
    pub(crate) fn submitted_prompts(&self) -> &[String] {
        &self.state.submitted_prompts
    }

    /// Composer content, joined on newlines: test read for the paste-drain
    /// handoff.
    #[cfg(test)]
    pub(crate) fn composer_text(&self) -> String {
        self.state.composer.lines().join("\n")
    }

    /// Take back an unchanged draft from an earlier submit.
    pub(in crate::tui) fn take_restored_prompt(&mut self) -> Option<PromptDraft> {
        self.state.submit_rejected = false;
        let restored = self
            .state
            .restored_prompt
            .take()
            .filter(|prompt| prompt.text == self.state.composer.lines().join("\n"))?;
        self.state.take_composer_raw();
        Some(restored)
    }

    /// Park the draft with its submission ID while the preview is away.
    pub(in crate::tui) fn take_held_draft(&mut self) -> PromptDraft {
        let text = self.state.take_composer_raw();
        let id = self.state.take_retry_id(&text);
        PromptDraft { text, id }
    }

    pub(in crate::tui) async fn paste_draft(&mut self, draft: PromptDraft) {
        self.paste_text_with_file_load(&draft.text).await;
        if draft.id.is_some() && draft.text == self.state.composer.lines().join("\n") {
            self.state.restored_prompt = Some(draft);
        }
    }

    /// Submit a frozen Enter directly so a completion picker cannot claim it.
    pub(in crate::tui) async fn submit_replayed_segment(&mut self, segment: PromptDraft) {
        self.paste_draft(segment).await;
        let text = self.state.take_composer_text();
        // The submit lock holds the segment as a draft, matching a live Enter.
        if self.state.in_flight {
            self.state.set_composer_text(&text);
            return;
        }
        super::send_prompt_now(&mut self.state, &mut self.toast_deadline, &text).await;
    }

    pub(in crate::tui) fn take_unsubmitted_draft(&mut self) -> PromptDraft {
        self.state.submit_rejected = false;
        self.take_held_draft()
    }

    #[cfg(test)]
    pub(crate) fn retry_prompt_id_for_test(&self) -> Option<&str> {
        self.state.restored_prompt.as_ref()?.id.as_deref()
    }

    /// Accept the next `count` submits without a daemon, holding the submit lock
    /// as a `Sent` response does until the turn-start echo clears it.
    #[cfg(test)]
    pub(crate) fn accept_submits_for_test(&mut self, count: usize) {
        self.state.accept_submits_for_test = count;
    }

    /// The socket's turn-start echo releasing the submit lock, for tests with no
    /// connection to deliver it.
    #[cfg(test)]
    pub(crate) fn end_turn_for_test(&mut self) {
        self.state.in_flight = false;
    }

    /// The session this view is streaming.
    pub fn session_id(&self) -> &str {
        &self.state.session_id
    }

    /// Whether the keyboard is routed to this view (interactive) rather
    /// than the home list (preview).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Enter interactive mode: the composer takes the keyboard and the caret
    /// shows. A pending approval re-grabs focus on the next reconcile.
    pub fn activate(&mut self) {
        self.state.interaction_changed();
        self.active = true;
        self.state.set_opened(true);
        if matches!(self.state.focus, super::input::Focus::Transcript) {
            self.state.focus = super::input::Focus::Composer;
        }
    }

    /// Leave interactive mode back to a read-only preview (Ctrl+Q). The
    /// view stays mounted and streaming.
    ///
    /// Drops the plugin pane overlay (#2467): it is modal and keyed off focus, so
    /// leaving it up would paint an unclosable panel over the home preview.
    pub fn deactivate(&mut self) {
        self.state.interaction_changed();
        self.active = false;
        self.state.set_opened(false);
        self.state.close_plugin_pane();
    }

    /// Await the next daemon-side event. Cancel-safe.
    pub async fn next_event(&mut self) -> EmbeddedEvent {
        tokio::select! {
            event = next_socket_event(&mut self.state) => EmbeddedEvent::Socket(event),
            Some(poll) = self.plugin_rx.recv() => EmbeddedEvent::Plugin(poll),
            Some(side) = self.session_info_rx.recv() => EmbeddedEvent::SessionInfo(side),
        }
    }

    /// Apply an event from [`Self::next_event`]. May perform HTTP work
    /// (replay, queue refresh); do not race this against other futures.
    pub async fn apply_event(&mut self, event: EmbeddedEvent) {
        match event {
            EmbeddedEvent::Socket(SocketEvent::Message(Some(msg))) => {
                apply_ws_burst(&mut self.state, &mut self.toast_deadline, msg).await;
            }
            EmbeddedEvent::Socket(SocketEvent::Message(None)) => {
                // Channel closed without an error frame: treat as a disconnect so
                // `next_event` stops polling the dead handle.
                self.state.disconnect_management();
                set_toast(
                    &mut self.state,
                    &mut self.toast_deadline,
                    "ws closed".into(),
                    ToastKind::Error,
                );
            }
            EmbeddedEvent::Socket(SocketEvent::Reconnected(result)) => {
                apply_reconnect(&mut self.state, &mut self.toast_deadline, result);
            }
            EmbeddedEvent::Socket(SocketEvent::Queue(entries)) => {
                self.state.set_queue_snapshot(entries);
            }
            EmbeddedEvent::Plugin(poll) => {
                if let Some(commands) = poll.commands {
                    self.state.plugin_commands = commands;
                }
                self.state.ingest_plugin_ui(poll.snapshot);
                drain_plugin_toast(&mut self.state, &mut self.toast_deadline);
            }
            EmbeddedEvent::SessionInfo(side) => super::apply_side_info(&mut self.state, side),
        }
        self.state.reconcile_interaction_authority();
    }

    /// Route one terminal event (key / paste / mouse) through the
    /// shared intent dispatcher. Returns `true` when the user asked to
    /// exit the view (Esc from the transcript).
    pub async fn handle_event(&mut self, evt: CrosstermEvent) -> Result<bool> {
        handle_terminal_event(&mut self.state, evt, &mut self.toast_deadline).await
    }

    /// Route pointer motion to the view's popups. Only an active view takes the
    /// mouse, as with clicks. True when a redraw is needed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.active && super::handle_hover(&mut self.state, col, row)
    }

    /// When the view next changes without an event (toast or notice expiry, or
    /// the next working frame).
    pub fn next_deadline(&self) -> Option<std::time::Instant> {
        super::next_wake(&self.state, self.toast_deadline).map(Instant::into_std)
    }

    /// Housekeeping run when [`Self::next_deadline`] passes:
    /// expire the toast and surface the next queued plugin
    /// notification. Returns `true` when something visible changed.
    pub fn tick(&mut self) -> bool {
        super::expire_toast(&mut self.state, &mut self.toast_deadline)
    }

    /// Render into `area` (the home view's preview body), stashing the computed
    /// layout in real frame coordinates so later mouse events hit-test against
    /// what is on screen. Returns the transcript geometry for drag-select.
    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
    ) -> Option<render::TranscriptGeometry> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        self.state.reconcile_interaction_authority();
        // The home view may have painted placeholder content this frame; the
        // structured renderer assumes an empty buffer and skips empty cells, so
        // reset the area or stale text shows through.
        frame.render_widget(ratatui::widgets::Clear, area);
        self.state.layout = Some(render::compute_layout(area, &self.state));
        Some(render::render(frame, area, theme, &self.state, self.active))
    }

    /// The transcript as the exact pre-wrapped rows the last render painted at
    /// `width` columns, so the home view's selection extraction slices match the
    /// on-screen geometry. Styles are irrelevant to extraction.
    pub fn selection_text(&self, width: u16) -> ratatui::text::Text<'static> {
        render::project_transcript(
            &self.state,
            &crate::tui::styles::Theme::default(),
            width,
            render::ToolOutputMode::Compact,
        )
    }

    /// Paste text into the composer, focusing it if needed, then load the file
    /// index when the paste leaves an open `@`-mention, so a paste forwarded from
    /// the home view lands in the same state a direct one would.
    pub async fn paste_text_with_file_load(&mut self, text: &str) {
        self.state.interaction_changed();
        if !text.is_empty() {
            self.state.restored_prompt = None;
        }
        super::paste_into_composer(&mut self.state, text);
        super::ensure_files_loaded(&mut self.state, &mut self.toast_deadline).await;
    }
}

#[cfg(test)]
mod retained_tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        http::StatusCode,
        routing::get,
        Router,
    };
    use std::{sync::Arc, time::Duration};

    fn prepared_text(view: &mut RetainedView, width: u16) -> &ratatui::text::Text<'static> {
        view.prepare_text(width, &Theme::default());
        view.rendered_text(width).unwrap()
    }

    #[tokio::test]
    async fn retained_refresh_failure_revokes_an_older_frame_receipt() {
        let mut row = crate::session::Instance::new("retained receipt", "/tmp");
        row.trash();
        let mut view = RetainedView::new(None, &row);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &Theme::default(), 0, true);
            })
            .unwrap();
        let revision = view
            .paint_token()
            .expect("retained projection was captured");
        assert!(view.matches_paint(revision));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        view.result = receiver;
        view.load = Some(tokio::spawn(async {}));
        sender
            .send(Err("controlled refresh failure".into()))
            .unwrap();
        assert!(view.tick());
        assert!(!view.matches_paint(revision));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_reader_recovers_initialization_and_uses_feed_path_roots() {
        use crate::acp::state::{DiffPreview, Event, ToolCall};
        let _app = crate::session::test_support::isolate_app_dir();
        let _discovery = crate::session::test_support::EnvGuard::unset(&[
            "AOE_DAEMON_URL",
            "AOE_DAEMON_TOKEN",
            "AOE_DAEMON_PASSPHRASE",
        ]);
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        let original = root.path().join("worktree");
        let repo = git2::Repository::init(&main).unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        crate::git::GitWorktree::new(main.clone())
            .unwrap()
            .create_worktree("retained-paths", &original, true, None)
            .unwrap();
        let mut inst = crate::session::Instance::new("retained paths", original.to_str().unwrap());
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "retained-paths".into(),
            main_repo_path: main.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
        state
            .acp_event_store
            .record(
                &inst.id,
                1,
                &Event::ToolCallStarted {
                    tool_call: ToolCall {
                        id: "edit".into(),
                        name: "Edit".into(),
                        kind: "edit".into(),
                        args_preview: "{}".into(),
                        prompt: None,
                        started_at: at,
                        parent_tool_call_id: None,
                        memory_recall: None,
                        tool_presentation: None,
                        diffs: vec![DiffPreview {
                            path: original.join("src/test.rs").to_string_lossy().into_owned(),
                            old_text: Some("before".into()),
                            new_text: Some("after".into()),
                            created_at: at,
                        }],
                    },
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state
            .acp_event_store
            .record(
                &inst.id,
                2,
                &Event::ToolCallCompleted {
                    tool_call_id: "edit".into(),
                    is_error: false,
                    content: "READ-ONLY-CONTENT".into(),
                    output: Vec::new(),
                    completed_at: at,
                    async_subagent: false,
                    output_redacted: false,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        inst.trash();
        assert!(matches!(
            crate::session::trash::relocate_worktree_to_trash(&mut inst),
            crate::session::trash::RelocateOutcome::Relocated { .. },
        ));
        assert!(!original.exists());
        assert_eq!(inst.pre_trash_project_path.as_deref(), original.to_str());
        *state.instances.write().await = vec![inst.clone()];
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for endpoint in [
            Some(DaemonEndpoint::new(
                url.clone(),
                None,
                crate::daemon::Source::Env,
            )),
            None,
            Some(DaemonEndpoint::new(
                "not a URL".into(),
                None,
                crate::daemon::Source::Env,
            )),
        ] {
            let mut view = RetainedView::new(endpoint, &inst);
            if view.load.is_none() {
                view.tick();
                assert!(view.load.is_none());
                assert!(view.next_read > Instant::now());
                assert!(
                    !view.tick(),
                    "discovery failure must respect the retry deadline"
                );
            }
            let _endpoint =
                crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_URL", &url)]);
            if view.load.is_none() {
                view.next_read = Instant::now();
                view.tick();
            }
            tokio::time::timeout(
                Duration::from_secs(5),
                view.load
                    .as_mut()
                    .expect("reader must retry without remount"),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(view.tick());
            let copied = prepared_text(&mut view, 80).to_string();
            assert!(copied.contains("Before: src/test.rs"), "{copied}");
            assert!(copied.contains("After: src/test.rs"), "{copied}");
            assert!(!copied.contains(original.to_str().unwrap()), "{copied}");
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 30)).unwrap();
            terminal
                .draw(|frame| {
                    view.render(frame, frame.area(), &Theme::default(), usize::MAX, true);
                })
                .unwrap();
            let painted: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(painted.contains("Before: src/test.rs"), "{painted}");
            assert!(!painted.contains(original.to_str().unwrap()), "{painted}");
        }
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "fixture server failed: {error}");
        }
    }

    #[test]
    fn retained_painted_cells_match_copy_across_styled_graphemes() {
        use crate::acp::state::Event;
        use ratatui::style::Modifier;
        use unicode_segmentation::UnicodeSegmentation;
        for prefix in ["ﾊﾟ", "♥️", "e\u{301}"] {
            let inst = crate::session::Instance::new("styled copy", "/tmp");
            let endpoint = DaemonEndpoint::new(
                "http://127.0.0.1:1".into(),
                None,
                crate::daemon::Source::Env,
            );
            let http = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
            let mut state = StructuredViewState::new(inst.id.clone(), endpoint, http, None);
            let mut model = crate::acp::transcript::TranscriptModel::new();
            model.apply_scoped_event(
                1,
                &Event::AgentMessageChunk {
                    text: format!("{prefix} **tail**"),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            );
            state.transcript.set_rows(model.into_rows());
            let mut view = RetainedView::new(None, &inst);
            view.state = Some(state);
            for width in [8, 32] {
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 30)).unwrap();
                let mut geometry = None;
                terminal
                    .draw(|frame| {
                        geometry = Some(
                            view.render(frame, frame.area(), &Theme::default(), usize::MAX, true)
                                .0,
                        );
                    })
                    .unwrap();
                let geometry = geometry.unwrap();
                let text = view.rendered_text(width).unwrap();
                let buffer = terminal.backend().buffer();
                for (index, line) in text.lines.iter().enumerate() {
                    let columns = crate::tui::components::text::line_columns(line, width);
                    let y = geometry.text_area.y + index as u16;
                    for (byte, grapheme) in columns.text.grapheme_indices(true) {
                        let x = geometry.text_area.x + columns.column_at(byte);
                        assert_eq!(
                            buffer[(x, y)].symbol(),
                            grapheme,
                            "{prefix}, width={width}, x={x}"
                        );
                    }
                    if let Some(byte) = columns.text.find("tail") {
                        let x = geometry.text_area.x + columns.column_at(byte);
                        assert_eq!(
                            columns.slice(x - geometry.text_area.x, x - geometry.text_area.x + 4),
                            "tail"
                        );
                        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
                    }
                }
            }
        }
    }

    #[test]
    fn retained_projection_tracks_width_theme_and_path_roots() {
        use crate::acp::state::{DiffPreview, Event, ToolCall};
        use ratatui::style::Color;
        let inst = crate::session::Instance::new("projection", "/repo");
        let endpoint = DaemonEndpoint::new(
            "http://127.0.0.1:1".into(),
            None,
            crate::daemon::Source::Env,
        );
        let http = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
        let mut state = StructuredViewState::new(inst.id.clone(), endpoint, http, None);
        let mut model = crate::acp::transcript::TranscriptModel::new();
        let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
        model.apply_scoped_event(
            1,
            &Event::ToolCallStarted {
                tool_call: ToolCall {
                    id: "projection".into(),
                    name: "ProjectionTool".into(),
                    kind: "edit".into(),
                    args_preview: "arguments ".repeat(12),
                    prompt: None,
                    started_at: at,
                    parent_tool_call_id: None,
                    memory_recall: None,
                    tool_presentation: None,
                    diffs: vec![DiffPreview {
                        path: "/repo/src/test.rs".into(),
                        old_text: Some("before".into()),
                        new_text: Some("after".into()),
                        created_at: at,
                    }],
                },
            },
            &crate::acp::event_sender::EventMetadata::history(),
        );
        model.apply_scoped_event(
            2,
            &Event::ToolCallCompleted {
                tool_call_id: "projection".into(),
                is_error: false,
                content: "BODY-TEXT ♥️ e\u{301} 界 END".into(),
                output: Vec::new(),
                completed_at: at,
                async_subagent: false,
                output_redacted: false,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        );
        state.transcript.set_rows(model.into_rows());
        let mut view = RetainedView::new(None, &inst);
        view.state = Some(state);
        assert!(view.rendered_text(80).is_none());
        for (width, color, relative) in [
            (80, Color::Red, false),
            (32, Color::Red, false),
            (80, Color::Cyan, false),
            (80, Color::Cyan, true),
        ] {
            view.state.as_mut().unwrap().path_roots =
                relative.then(|| crate::acp::session_paths::SessionPathRoots {
                    id: inst.id.clone(),
                    project_path: "/repo".into(),
                    main_repo_path: None,
                    workspace_repos: Vec::new(),
                });
            let theme = Theme {
                text: color,
                ..Theme::default()
            };
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 40)).unwrap();
            let mut geometry = None;
            terminal
                .draw(|frame| {
                    geometry = Some(view.render(frame, frame.area(), &theme, usize::MAX, true).0);
                })
                .unwrap();
            let geometry = geometry.unwrap();
            let copied = view.rendered_text(width).unwrap().to_string();
            assert!(copied.contains("BODY-TEXT ♥️ e\u{301} 界 END"));
            let path = if relative {
                "Before: src/test.rs"
            } else {
                "Before: /repo/src/test.rs"
            };
            assert!(copied.contains(path), "{copied}");
            assert!(view.rendered_text(width - 1).is_none());
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, geometry.text_area.y)].fg, color);
            let painted: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
            assert!(painted.contains("ProjectionTool"));
            assert!(painted.contains(path));
        }
    }

    #[test]
    fn trash_home_reaches_history_beyond_u16_lines() {
        let inst = crate::session::Instance::new("large retained", "/tmp");
        let endpoint = DaemonEndpoint::new(
            "http://127.0.0.1:1".into(),
            None,
            crate::daemon::Source::Env,
        );
        let http = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
        let mut state = StructuredViewState::new(inst.id.clone(), endpoint, http, None);
        let mut model = crate::acp::transcript::TranscriptModel::new();
        model.apply_scoped_event(
            1,
            &crate::acp::state::Event::AgentMessageChunk {
                text: format!(
                    "oldest retained text\n\n{}newest retained text",
                    "line\n\n".repeat(70_000)
                ),
                message_id: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        );
        state.transcript.merge_server_rows(model.rows().to_vec());
        let mut view = RetainedView::new(None, &inst);
        view.state = Some(state);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
        let mut first = usize::MAX;
        terminal
            .draw(|frame| {
                first = view
                    .render(frame, frame.area(), &Theme::default(), usize::MAX, false)
                    .0
                    .first_line;
            })
            .unwrap();
        assert_eq!(first, 0, "Home must reach the oldest retained line");
    }

    #[test]
    fn retained_tool_output_is_readable_and_copyable_without_preview_limits() {
        use crate::acp::state::{Event, ToolCall};
        for kind in ["execute", "read", "edit", "delete", "unknown"] {
            for failed in [false, true] {
                let inst = crate::session::Instance::new("retained output", "/tmp");
                let endpoint = DaemonEndpoint::new(
                    "http://127.0.0.1:1".into(),
                    None,
                    crate::daemon::Source::Env,
                );
                let http = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
                let mut state = StructuredViewState::new(inst.id.clone(), endpoint, http, None);
                let mut model = crate::acp::transcript::TranscriptModel::new();
                let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
                model.apply_scoped_event(
                    1,
                    &Event::ToolCallStarted {
                        tool_call: ToolCall {
                            id: "tool".into(),
                            name: "RetainedTool".into(),
                            kind: kind.into(),
                            args_preview: format!("{}\nARGUMENT-END", "argument ".repeat(40)),
                            prompt: None,
                            started_at: at,
                            parent_tool_call_id: None,
                            memory_recall: None,
                            tool_presentation: None,
                            diffs: if kind == "edit" {
                                vec![crate::acp::state::DiffPreview {
                                    path: "/tmp/retained.txt".into(),
                                    old_text: Some("before".into()),
                                    new_text: Some("changed\n".repeat(30) + "DIFF-END"),
                                    created_at: at,
                                }]
                            } else {
                                Vec::new()
                            },
                        },
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                );
                let output = (0..40)
                    .map(|i| format!("output-{i:02}\n"))
                    .collect::<String>()
                    + "OUTPUT-END";
                let blocks = if kind == "unknown" {
                    vec![
                        crate::acp::state::ToolOutputBlock::Text {
                            text: output.clone(),
                        },
                        crate::acp::state::ToolOutputBlock::Image {
                            mime_type: "image/png".into(),
                            data: Some("BINARY-NOT-TEXT".into()),
                            uri: None,
                        },
                    ]
                } else {
                    Vec::new()
                };
                model.apply_scoped_event(
                    2,
                    &Event::ToolCallCompleted {
                        tool_call_id: "tool".into(),
                        is_error: failed,
                        content: if kind == "unknown" {
                            "FALLBACK-NOT-DISPLAYED".into()
                        } else {
                            output
                        },
                        output: blocks,
                        completed_at: at,
                        async_subagent: false,
                        output_redacted: false,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                );
                state.transcript.set_rows(model.into_rows());
                let mut view = RetainedView::new(None, &inst);
                view.state = Some(state);
                for width in [32, 80] {
                    let copied = prepared_text(&mut view, width)
                        .lines
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        copied.contains("ARGUMENT-END"),
                        "{kind}, failed={failed}: {copied}"
                    );
                    for i in 0..40 {
                        assert!(
                            copied.contains(&format!("output-{i:02}")),
                            "{kind}, failed={failed}: missing output-{i:02}"
                        );
                    }
                    assert!(copied.contains("OUTPUT-END"));
                    assert!(!copied.contains("press `o`"));
                    if kind == "edit" {
                        assert!(copied.contains("DIFF-END"));
                    }
                    if kind == "unknown" {
                        assert!(copied.contains("[image image/png]"));
                        assert!(!copied.contains("BINARY-NOT-TEXT"));
                        assert!(!copied.contains("FALLBACK-NOT-DISPLAYED"));
                    }
                    let mut terminal =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 12))
                            .unwrap();
                    terminal
                        .draw(|frame| {
                            view.render(frame, frame.area(), &Theme::default(), 0, true);
                        })
                        .unwrap();
                    let painted: String = terminal
                        .backend()
                        .buffer()
                        .content()
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect();
                    assert!(
                        painted.contains("OUTPUT-END"),
                        "{kind}, failed={failed}: {painted}"
                    );
                }
            }
        }
    }

    #[test]
    fn retained_media_completion_preserves_text_fallback() {
        use crate::acp::state::{Event, ToolOutputBlock};
        let image = ToolOutputBlock::Image {
            mime_type: "image/png".into(),
            data: Some("BINARY-HIDDEN".into()),
            uri: None,
        };
        let resource = |text: Option<&str>| ToolOutputBlock::Resource {
            uri: "fixture-resource".into(),
            mime_type: None,
            text: text.map(str::to_owned),
            data: Some("BINARY-HIDDEN".into()),
        };
        let cases = [
            (vec![image.clone()], "", "BUFFER-TEXT"),
            (
                vec![
                    image.clone(),
                    ToolOutputBlock::Text {
                        text: String::new(),
                    },
                ],
                "",
                "BUFFER-TEXT",
            ),
            (vec![resource(Some(""))], "", "BUFFER-TEXT"),
            (
                vec![
                    resource(None),
                    ToolOutputBlock::Audio {
                        mime_type: "audio/wav".into(),
                        data: Some("BINARY-HIDDEN".into()),
                    },
                    ToolOutputBlock::ResourceLink {
                        uri: "fixture-link".into(),
                        name: "link".into(),
                        mime_type: None,
                    },
                ],
                "",
                "BUFFER-TEXT",
            ),
            (vec![image.clone()], "EXPLICIT-TEXT", "EXPLICIT-TEXT"),
            (
                vec![
                    image,
                    ToolOutputBlock::Text {
                        text: "FINAL-TEXT".into(),
                    },
                ],
                "FINAL-TEXT",
                "FINAL-TEXT",
            ),
            (vec![resource(Some("RESOURCE-TEXT"))], "", "RESOURCE-TEXT"),
        ];
        for (blocks, final_text, expected) in cases {
            for failed in [false, true] {
                let inst = crate::session::Instance::new("retained media", "/tmp");
                let endpoint = DaemonEndpoint::new(
                    "http://127.0.0.1:1".into(),
                    None,
                    crate::daemon::Source::Env,
                );
                let http = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
                let mut state = StructuredViewState::new(inst.id.clone(), endpoint, http, None);
                let mut model = crate::acp::transcript::TranscriptModel::new();
                model.apply_scoped_event(
                    1,
                    &Event::ToolCallContent {
                        tool_call_id: "media".into(),
                        content: "BUFFER-TEXT".into(),
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                );
                model.apply_scoped_event(
                    2,
                    &Event::ToolCallCompleted {
                        tool_call_id: "media".into(),
                        is_error: failed,
                        content: final_text.into(),
                        output: blocks.clone(),
                        completed_at: crate::time::Timestamp::now(),
                        async_subagent: false,
                        output_redacted: false,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                );
                state.transcript.set_rows(model.into_rows());
                let mut view = RetainedView::new(None, &inst);
                view.state = Some(state);
                for width in [32, 80] {
                    let copied = prepared_text(&mut view, width).to_string();
                    let mut terminal =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20))
                            .unwrap();
                    terminal
                        .draw(|frame| {
                            view.render(frame, frame.area(), &Theme::default(), 0, true);
                        })
                        .unwrap();
                    let painted: String = terminal
                        .backend()
                        .buffer()
                        .content()
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect();
                    for text in [&copied, &painted] {
                        assert_eq!(
                            text.matches(expected).count(),
                            1,
                            "failed={failed}, width={width}: {text}"
                        );
                        if expected != "BUFFER-TEXT" {
                            assert!(!text.contains("BUFFER-TEXT"));
                        }
                        assert!(!text.contains("BINARY-HIDDEN"));
                        if blocks
                            .iter()
                            .any(|block| matches!(block, ToolOutputBlock::Image { .. }))
                        {
                            assert_eq!(text.matches("[image image/png]").count(), 1);
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn retained_empty_history_does_not_hide_known_loss() {
        for empty in [false, true] {
            for incomplete in [false, true] {
                let inst = crate::session::Instance::new("retained state", "/tmp");
                let mut model = crate::acp::transcript::TranscriptModel::new();
                if !empty {
                    model.apply_scoped_event(
                        1,
                        &crate::acp::state::Event::AgentMessageChunk {
                            text: "retained message".into(),
                            message_id: None,
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    );
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let mut view = RetainedView::new(None, &inst);
                view.result = rx;
                view.load = Some(tokio::spawn(async {}));
                let highest_seq = model.last_seq();
                tx.send(Ok(Some((
                    crate::acp::client::http::RetainedReplay {
                        transcript: model.into_retained(),
                        highest_seq,
                        coverage: if highest_seq == 0 {
                            Vec::new()
                        } else {
                            vec![(1, highest_seq)]
                        },
                        incomplete,
                        history_identity: "fixture".into(),
                    },
                    Some(false),
                ))))
                .unwrap();
                assert!(view.tick());
                for width in [32, 100] {
                    let mut terminal =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 30))
                            .unwrap();
                    terminal
                        .draw(|frame| {
                            view.render(frame, frame.area(), &Theme::default(), 0, false);
                        })
                        .unwrap();
                    let painted: String = terminal
                        .backend()
                        .buffer()
                        .content()
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect();
                    assert_eq!(
                        painted.contains("incomplete"),
                        incomplete,
                        "empty={empty}, width={width}: {painted}"
                    );
                    assert_eq!(
                        painted.contains("No readable"),
                        empty,
                        "incomplete={incomplete}, width={width}: {painted}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn retained_snapshot_exposes_unfinished_and_orphan_output() {
        use crate::acp::state::{Event, ToolCall};
        for started in [false, true] {
            let inst = crate::session::Instance::new("unfinished", "/tmp");
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            if started {
                state
                    .acp_event_store
                    .record(
                        &id,
                        1,
                        &Event::ToolCallStarted {
                            tool_call: ToolCall {
                                id: "unfinished".into(),
                                name: "RetainedTool".into(),
                                kind: "execute".into(),
                                args_preview: "{}".into(),
                                prompt: None,
                                started_at: crate::time::Timestamp::now(),
                                parent_tool_call_id: None,
                                memory_recall: None,
                                tool_presentation: None,
                                diffs: Vec::new(),
                            },
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            for (seq, text) in [
                (2, "superseded output"),
                (3, "unfinished output\nUNFINISHED-TAIL"),
            ] {
                state
                    .acp_event_store
                    .record(
                        &id,
                        seq,
                        &Event::ToolCallContent {
                            tool_call_id: "unfinished".into(),
                            content: text.into(),
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            let app = Router::new()
                .route(
                    "/api/sessions/{id}/acp/replay",
                    get(crate::server::api::acp_replay),
                )
                .with_state(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = DaemonEndpoint::new(
                format!("http://{}", listener.local_addr().unwrap()),
                None,
                crate::daemon::Source::Env,
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut view = RetainedView::new(Some(endpoint), &inst);
            tokio::time::timeout(Duration::from_secs(5), view.load.as_mut().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert!(view.tick());
            let copied = prepared_text(&mut view, 80).to_string();
            assert!(
                copied.contains("UNFINISHED-TAIL"),
                "started={started}: {copied}"
            );
            assert!(!copied.contains("superseded output"));
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
            terminal
                .draw(|frame| {
                    view.render(frame, frame.area(), &Theme::default(), 0, true);
                })
                .unwrap();
            let painted: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(painted.contains("UNFINISHED-TAIL"));
            for marker in ['✓', '✗', '◼'] {
                assert!(!painted.contains(marker));
            }
            server.abort();
            if let Err(error) = server.await {
                assert!(error.is_cancelled(), "fixture server failed: {error}");
            }
        }
    }

    #[tokio::test]
    async fn retained_reader_acquires_late_stop_without_remount() {
        use crate::acp::state::{Event, ToolCall};
        for summary_races in [false, true] {
            let mut inst = crate::session::Instance::new("late retained output", "/tmp");
            inst.trash();
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            state
                .acp_event_store
                .record(
                    &id,
                    1,
                    &Event::ToolCallStarted {
                        tool_call: ToolCall {
                            id: "pending".into(),
                            name: "PendingTool".into(),
                            kind: "execute".into(),
                            args_preview: "{}".into(),
                            prompt: None,
                            started_at: crate::time::Timestamp::now(),
                            parent_tool_call_id: None,
                            memory_recall: None,
                            tool_presentation: None,
                            diffs: Vec::new(),
                        },
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            state
                .acp_event_store
                .record(
                    &id,
                    2,
                    &Event::ToolCallContent {
                        tool_call_id: "pending".into(),
                        content: "BEFORE-TEARDOWN".into(),
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            if summary_races {
                state
                    .acp_event_store
                    .record(
                        &id,
                        4,
                        &Event::ConversationSummary {
                            text: "CONCURRENT-SUMMARY".into(),
                            summarized_until_seq: 2,
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            let app = Router::new()
                .route(
                    "/api/sessions/{id}/acp/replay",
                    get(crate::server::api::acp_replay),
                )
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = DaemonEndpoint::new(
                format!("http://{}", listener.local_addr().unwrap()),
                None,
                crate::daemon::Source::Env,
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut view = RetainedView::new(Some(endpoint), &inst);
            tokio::time::timeout(Duration::from_secs(5), view.load.as_mut().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert!(view.tick());
            let before = prepared_text(&mut view, 80).to_string();
            assert!(before.contains("BEFORE-TEARDOWN"));
            assert!(before.contains("completion unavailable"));
            if !summary_races {
                state
                    .acp_event_store
                    .record(
                        &id,
                        3,
                        &Event::ToolCallContent {
                            tool_call_id: "pending".into(),
                            content: "AFTER-TEARDOWN".into(),
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            state
                .acp_event_store
                .record_at(
                    &id,
                    if summary_races { 3 } else { 4 },
                    &Event::Stopped {
                        reason: "teardown complete".into(),
                        initiator: None,
                    },
                    crate::time::Timestamp::now().as_millis(),
                )
                .unwrap();
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    ticker.tick().await;
                    view.tick();
                    if prepared_text(&mut view, 80).to_string().contains('◼') {
                        break;
                    }
                }
            })
            .await
            .expect("mounted reader must acquire persisted final output without reselection");
            let copied = prepared_text(&mut view, 80).to_string();
            let expected = if summary_races {
                "BEFORE-TEARDOWN"
            } else {
                "AFTER-TEARDOWN"
            };
            assert!(copied.contains(expected));
            if summary_races {
                assert!(copied.contains("CONCURRENT-SUMMARY"));
                assert!(!view.message.contains("incomplete"));
            }
            assert!(!copied.contains("completion unavailable"));
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
            terminal
                .draw(|frame| {
                    view.render(frame, frame.area(), &Theme::default(), 0, true);
                })
                .unwrap();
            let painted: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(painted.contains(expected));
            server.abort();
            if let Err(error) = server.await {
                assert!(error.is_cancelled(), "fixture server failed: {error}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_refresh_preserves_content_on_failure_and_replaces_reset_history() {
        use crate::acp::state::Event;
        use axum::{middleware, response::IntoResponse};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let _app = crate::session::test_support::isolate_app_dir();
        let _discovery = crate::session::test_support::EnvGuard::unset(&[
            "AOE_DAEMON_URL",
            "AOE_DAEMON_TOKEN",
            "AOE_DAEMON_PASSPHRASE",
        ]);
        let inst = crate::session::Instance::new("refresh transitions", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        for seq in 1..=2 {
            state
                .acp_event_store
                .record(
                    &id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: "ORIGINAL-RETAINED\n\n".into(),
                        message_id: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        let failing = Arc::new(AtomicBool::new(false));
        let full_reads = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state.clone())
            .layer(middleware::from_fn_with_state(
                (failing.clone(), full_reads.clone()),
                |State((failing, full_reads)): State<(Arc<AtomicBool>, Arc<AtomicUsize>)>,
                 request: axum::extract::Request,
                 next: middleware::Next| async move {
                    if failing.load(Ordering::SeqCst) {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        let query = axum::extract::Query::<crate::acp::protocol::ReplayQuery>::try_from_uri(request.uri()).unwrap().0;
                        if query.since != u64::MAX {
                            full_reads.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let _endpoint =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_URL", &endpoint.base_url)]);
        let replacement_app = app.clone();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut view = RetainedView::new(Some(endpoint), &inst);
        async fn finish(view: &mut RetainedView) -> bool {
            tokio::time::timeout(Duration::from_secs(5), view.load.as_mut().unwrap())
                .await
                .unwrap()
                .unwrap();
            view.tick()
        }
        async fn refresh(view: &mut RetainedView) -> bool {
            view.next_read = Instant::now();
            assert!(
                !view.tick(),
                "starting a read must not invalidate selection"
            );
            finish(view).await
        }
        assert!(finish(&mut view).await);
        assert!(prepared_text(&mut view, 80)
            .to_string()
            .contains("ORIGINAL-RETAINED"));
        assert!(!view.tick(), "not due");
        assert!(
            !refresh(&mut view).await,
            "unchanged metadata must not invalidate selection"
        );
        state.acp_event_store.delete_session(&id);
        for seq in 1..=2 {
            state
                .acp_event_store
                .record(
                    &id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: "KEEP-ON-ERROR\n\n".into(),
                        message_id: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        assert!(
            refresh(&mut view).await,
            "same sequence bounds must not hide replacement"
        );
        let changed = prepared_text(&mut view, 80).to_string();
        assert!(changed.contains("KEEP-ON-ERROR"));
        assert!(!changed.contains("ORIGINAL-RETAINED"));
        failing.store(true, Ordering::SeqCst);
        assert!(refresh(&mut view).await);
        assert!(view.message.contains("503"));
        assert!(view
            .rendered_text(80)
            .unwrap()
            .to_string()
            .contains("KEEP-ON-ERROR"));
        assert!(
            !refresh(&mut view).await,
            "identical failure must not redraw"
        );
        failing.store(false, Ordering::SeqCst);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let replacement_url = format!("http://{}", listener.local_addr().unwrap());
        let _replacement =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_URL", &replacement_url)]);
        let replacement = tokio::spawn(async move {
            axum::serve(listener, replacement_app).await.unwrap();
        });
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "fixture server failed: {error}");
        }
        state.acp_event_store.delete_session(&id);
        for seq in 1..=2 {
            state
                .acp_event_store
                .record(
                    &id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: "REPLACEMENT-CONTENT\n\n".into(),
                        message_id: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        assert!(
            refresh(&mut view).await,
            "recovery at unchanged watermark must reload"
        );
        assert!(!view.message.contains("failed"));
        assert!(prepared_text(&mut view, 80)
            .to_string()
            .contains("REPLACEMENT-CONTENT"));
        assert!(!prepared_text(&mut view, 80)
            .to_string()
            .contains("KEEP-ON-ERROR"));
        state.acp_event_store.delete_session(&id);
        assert!(refresh(&mut view).await);
        assert!(prepared_text(&mut view, 80).lines.is_empty());
        assert!(view.message.contains("No readable retained ACP content"));
        state
            .acp_event_store
            .record(
                &id,
                1,
                &Event::AgentMessageChunk {
                    text: "RESET-RETAINED".into(),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(refresh(&mut view).await);
        let text = prepared_text(&mut view, 80).to_string();
        assert!(text.contains("RESET-RETAINED"));
        assert!(!text.contains("KEEP-ON-ERROR"));
        state
            .acp_event_store
            .record(
                &id,
                3,
                &Event::AgentMessageChunk {
                    text: "AFTER-GAP".into(),
                    message_id: Some("after-gap".into()),
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(refresh(&mut view).await);
        assert!(view.message.contains("incomplete"));
        let previous_reads = full_reads.load(Ordering::SeqCst);
        for unrelated_write in [false, true] {
            if unrelated_write {
                state
                    .acp_event_store
                    .record(
                        "unrelated",
                        1,
                        &Event::Stopped {
                            reason: "done".into(),
                            initiator: None,
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            assert!(!refresh(&mut view).await);
            assert_eq!(
                full_reads.load(Ordering::SeqCst),
                previous_reads,
                "unchanged retention gaps must not refetch or refold history"
            );
        }
        state
            .acp_event_store
            .record_at(
                &id,
                2,
                &Event::AgentMessageChunk {
                    text: "BACKFILLED".into(),
                    message_id: Some("backfill".into()),
                },
                crate::time::Timestamp::now().as_millis(),
            )
            .unwrap();
        assert!(refresh(&mut view).await);
        assert!(!view.message.contains("incomplete"));
        assert!(prepared_text(&mut view, 80)
            .to_string()
            .contains("BACKFILLED"));
        assert_eq!(full_reads.load(Ordering::SeqCst), previous_reads + 1);
        replacement.abort();
        if let Err(error) = replacement.await {
            assert!(
                error.is_cancelled(),
                "replacement fixture server failed: {error}"
            );
        }
    }

    #[tokio::test]
    async fn obsolete_read_is_cancelled_and_failure_does_not_become_empty_history() {
        let started = Arc::new(tokio::sync::Notify::new());
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(
                    |Path(id): Path<String>,
                     axum::extract::Query(query): axum::extract::Query<
                        crate::acp::protocol::ReplayQuery,
                    >,
                     State(started): State<Arc<tokio::sync::Notify>>| async move {
                        use axum::response::IntoResponse;
                        if id == "obsolete" || (id == "refresh" && query.since == u64::MAX) {
                            started.notify_one();
                            std::future::pending::<()>().await;
                        }
                        if id == "refresh" {
                            return axum::Json(serde_json::json!({
                                "frames": [], "lost": false, "highest_seq": 0,
                                "lowest_seq": null, "next_cursor": null, "has_more": false,
                                "history_identity": "refresh-fixture",
                            }))
                            .into_response();
                        }
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    },
                ),
            )
            .with_state(started.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut inst = crate::session::Instance::new("retained", "/tmp");
        inst.trashed_at = Some(crate::time::Timestamp::now());
        for id in ["obsolete", "refresh"] {
            inst.id = id.into();
            let mut obsolete = RetainedView::new(Some(endpoint.clone()), &inst);
            if id == "refresh" {
                tokio::time::timeout(Duration::from_secs(5), obsolete.load.as_mut().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(obsolete.tick());
                obsolete.next_read = Instant::now();
                assert!(!obsolete.tick());
            }
            tokio::time::timeout(Duration::from_secs(5), started.notified())
                .await
                .unwrap();
            let task = obsolete.load.as_ref().unwrap().abort_handle();
            for _ in 0..10 {
                assert!(!obsolete.tick());
            }
            drop(obsolete);
            tokio::time::timeout(Duration::from_secs(5), async {
                while !task.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        inst.id = "failed".into();
        let mut failed = RetainedView::new(Some(endpoint), &inst);
        tokio::time::timeout(Duration::from_secs(5), failed.load.as_mut().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(failed.tick());
        assert!(failed.message.contains("503"), "{}", failed.message);
        assert!(prepared_text(&mut failed, 60).lines.is_empty());
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "fixture server failed: {error}");
        }
    }
}
