//! Main TUI application

use anyhow::{Context, Result};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::prelude::*;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use super::home::update_bar::{DrawnBar, UpdateBar};
use super::home::{bindings, HomeView, TerminalMode};
use super::image_pull::{
    self, Applied, ImageOffer, PullAnswer, PullReport, PullRequest, PullWatch, SharedSource,
    CANCEL_NO_ID,
};
use super::styles::Theme;
use crate::containers::image_update::ImageUpdate;
use crate::session::config::AppStateConfig;
use crate::session::{get_update_settings, update_app_state, Config};
use crate::tmux::AvailableTools;
use crate::update::{check_for_update, UpdateInfo};
use crate::util::open_url::open_url;

const PREVIEW_WHEEL_DRAIN_WINDOW: Duration = Duration::from_millis(2);

/// Coalesce consecutive wheel events matching `(kind, col, row, modifiers)` up
/// to `max_batch` within one fixed `drain_window` deadline. Returns
/// `(batched_count, deferred_result)` so non-matching events and I/O errors are
/// never lost or reordered.
async fn coalesce_preview_wheel<S>(
    stream: &mut S,
    kind: MouseEventKind,
    col: u16,
    row: u16,
    modifiers: KeyModifiers,
    max_batch: usize,
    drain_window: Duration,
) -> (usize, Option<std::io::Result<Event>>)
where
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + drain_window;
    let mut count = 1usize;
    let mut deferred = None;
    while count < max_batch {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(Event::Mouse(m))))
                if m.kind == kind
                    && m.column == col
                    && m.row == row
                    && m.modifiers == modifiers =>
            {
                count += 1;
            }
            Ok(Some(res)) => {
                deferred = Some(res);
                break;
            }
            Ok(None) | Err(_) => break,
        }
    }
    (count, deferred)
}

/// Gap between periodic update re-check evaluations, keeping the config read off the ~20Hz loop.
const UPDATE_CHECK_THROTTLE_GAP: Duration = Duration::from_secs(60);

const PERIODIC_RECHECK_INTERVAL: Duration =
    Duration::from_secs(crate::update::UPDATE_CHECK_INTERVAL_HOURS * 3600);

/// Inter-key gap under which printable keys join a paste burst. Mosh strips
/// bracketed-paste markers, so pastes arrive as a tight stream of key events.
const PASTE_BURST_INTER_KEY_MS: u64 = 5;

/// Shorter bursts are replayed as individual keys so typing isn't mistaken for a paste.
const PASTE_BURST_MIN_LEN: usize = 3;

struct UpdateStatus {
    text: String,
    expires_at: Option<std::time::Instant>,
    /// A persistent status this one covers, shown again when this one expires.
    beneath: Option<Box<UpdateStatus>>,
}

impl UpdateStatus {
    fn persistent(text: String) -> Self {
        Self {
            text,
            expires_at: None,
            beneath: None,
        }
    }

    fn transient(text: String) -> Self {
        Self {
            text,
            expires_at: Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
            beneath: None,
        }
    }

    fn is_expired(&self) -> bool {
        match self.expires_at {
            Some(deadline) => std::time::Instant::now() >= deadline,
            None => false,
        }
    }
}

pub type TuiBackend = crate::tui::hyperlink::HyperlinkBackend<super::terminal_output::Output>;

struct PendingPresentation {
    frame: super::terminal_output::FrameId,
    mouse_capture: bool,
    retained: Option<u64>,
    structured: Option<u64>,
    confirmation: Option<super::home::ConfirmationToken>,
    rows: Option<super::home::HomeRowsPaint>,
    update_bar: Option<DrawnBar>,
}

/// Sends a pull request to the Daemon, with a cancel's flight. Replaceable so tests can answer
/// requests themselves.
type PullRunner = Box<
    dyn FnMut(PullRequest, String, Option<u64>) -> tokio::sync::oneshot::Receiver<PullAnswer>
        + Send,
>;

/// Sends an image update's dismissal to the Daemon, which answers whether it saved it.
type DismissRunner = Box<dyn FnMut(String) -> tokio::sync::oneshot::Receiver<bool> + Send>;

const CANCEL_UNSENT: &str = "Nothing was cancelled: the Daemon didn't answer the download's start.";
const DISMISS_UNSAVED: &str = "Hidden for this session: the Daemon couldn't save it";

use super::home::bindings::CONFIRM_CANCEL_PULL;

fn run_dismiss_request(
    source: &SharedSource,
    digest: String,
) -> tokio::sync::oneshot::Receiver<bool> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let source = source.clone();
    tokio::spawn(async move {
        _ = tx.send(source.dismiss(&digest).await);
    });
    rx
}

fn run_pull_request(
    source: &SharedSource,
    request: PullRequest,
    image: String,
    flight: Option<u64>,
) -> tokio::sync::oneshot::Receiver<PullAnswer> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let source = source.clone();
    tokio::spawn(async move {
        let answer = source.run(&image, request, flight).await;
        _ = tx.send(answer);
    });
    rx
}

/// What the banner polls need redrawn this loop.
struct BannerRedraw {
    clear: bool,
    repaint: bool,
}

pub struct App {
    _clipboard: super::clipboard::Executor,
    home: HomeView,
    tool_detection: Option<ToolDetection>,
    available_tools_rx: Option<tokio::sync::oneshot::Receiver<DetectedTools>>,
    pending_forced_tool_detection: bool,
    startup_dialogs_pending: bool,
    suppress_first_run_dialogs: bool,
    force_update_check: bool,
    should_quit: bool,
    theme: Theme,
    /// Guards `set_theme`: the config watcher re-dispatches the theme on every
    /// save, and a needless apply forces a flickering full clear.
    theme_name: String,
    theme_palette_mode: bool,
    needs_redraw: bool,
    update_info: Option<UpdateInfo>,
    update_rx: Option<tokio::sync::oneshot::Receiver<anyhow::Result<UpdateInfo>>>,
    update_status: Option<UpdateStatus>,
    update_status_rx: Option<tokio::sync::oneshot::Receiver<anyhow::Result<()>>>,
    /// Snoozed via Ctrl+x until a newer release ships.
    dismissed_update_version: Option<String>,
    image_update: Option<ImageUpdate>,
    pull: PullWatch,
    /// The pull request in flight and where its answer arrives.
    pull_rx: Option<(PullRequest, tokio::sync::oneshot::Receiver<PullAnswer>)>,
    /// The image the watched pull is of, so a changed default can't redirect its requests;
    /// empty for the Daemon's default.
    pull_image: String,
    /// A Cancel asked for while the Start is in flight; sent once the Start's answer shows the pull.
    cancel_after_start: bool,
    /// The update a pull this TUI watched just installed, so a stale offer of it stays away. It
    /// keeps the image: another tag can share the digest and still be out of date.
    pulled_image: Option<ImageUpdate>,
    /// The last poll's image and the command it says to run instead of a Daemon pull, for the
    /// gated line: a refusal doesn't carry it.
    pull_command: Option<(String, String)>,
    pull_runner: PullRunner,
    next_pull_poll: std::time::Instant,
    /// Hidden with Ctrl+X this session. The Daemon keeps the dismissal and offers it no more.
    dismissed_image_digest: Option<String>,
    dismiss_runner: DismissRunner,
    dismiss_rx: Option<tokio::sync::oneshot::Receiver<bool>>,
    /// The update bar's last drawn line: the only one its keys act on.
    drawn_bar: Option<DrawnBar>,
    /// Optional so it can be dropped before spawning children: its stdin
    /// reader thread would compete with `tmux attach`.
    event_stream: Option<EventStream>,
    /// Whether xterm mouse tracking is engaged right now.
    mouse_captured: bool,
    /// Whether config permits mouse tracking at all.
    mouse_capture_allowed: bool,
    host_title: super::host_title::HostTitleTracker,
    pending_presentation: Option<PendingPresentation>,
    pending_burst_enter: Option<(u64, KeyEvent)>,
    /// Mosh mangles mouse-tracking escapes, so capture is never enabled under it.
    mosh_active: bool,
    // Actions that need the async loop, picked up after `execute_action`.
    pending_structured_view_open: Option<String>,
    pending_operation_retry: Option<OperationRetryIntent>,
    pending_view_switch: Option<String>,

    pending_smart_rename: Option<String>,
    daemon_restart: Option<DaemonRestart>,
    dashboard_stop_request: Option<DashboardStopRequest>,
    dashboard_stop: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
    dashboard_launch: Option<
        tokio::sync::oneshot::Receiver<
            Result<crate::cli::serve::TuiDashboardLaunch, crate::tui::dialogs::ServeLaunchFailure>,
        >,
    >,
    /// Debounce for structured preview-on-select, so fast navigation doesn't
    /// connect a WebSocket per keystroke.
    preview_mount_pending: Option<(String, std::time::Instant)>,
    /// A preview mount in flight and the row it targets. Connecting replays the
    /// session's whole transcript, so it runs off the event loop.
    structured_mount: Option<(
        String,
        tokio::sync::oneshot::Receiver<
            Result<crate::tui::structured_view::embedded::EmbeddedView, String>,
        >,
    )>,
    /// The row whose mount failed, so reselecting it doesn't retry every tick.
    structured_mount_failed: Option<String>,
    pending_install_version: Option<String>,
    /// The running binary keeps its old version until restart, so this stops
    /// periodic re-checks from re-offering a release we already installed.
    last_installed_version_in_session: Option<String>,
}

/// What the detection worker reports: the terminal tools.
#[derive(Debug)]
struct DetectedTools {
    tools: AvailableTools,
}

struct ToolDetection {
    cancel: tokio_util::sync::CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ToolDetection {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The worker reaps its independently grouped probe before the TUI can exit.
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                tracing::warn!(target: "tui.startup", "agent detection worker panicked during shutdown");
            }
        }
    }
}

fn theme_apply_needed(current: (&str, bool), next: (&str, bool)) -> bool {
    current != next
}

/// Ignores SIGINT/SIGQUIT while alive. With raw mode off for a child process,
/// Ctrl+C would otherwise kill aoe and every session it manages.
#[cfg(unix)]
struct IgnoreSignalsGuard {
    prev_sigint: Option<nix::sys::signal::SigAction>,
    prev_sigquit: Option<nix::sys::signal::SigAction>,
}

#[cfg(unix)]
impl IgnoreSignalsGuard {
    fn new() -> Self {
        use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

        let ignore = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());

        // SAFETY: SIG_IGN is async-signal-safe per POSIX, which is the only
        // requirement for sigaction calls made outside a signal handler.
        let prev_sigint = unsafe { sigaction(Signal::SIGINT, &ignore) }
            .inspect_err(|e| tracing::warn!(target: "tui.input", "Failed to ignore SIGINT: {}", e))
            .ok();
        // SAFETY: see above.
        let prev_sigquit = unsafe { sigaction(Signal::SIGQUIT, &ignore) }
            .inspect_err(|e| tracing::warn!(target: "tui.input", "Failed to ignore SIGQUIT: {}", e))
            .ok();

        Self {
            prev_sigint,
            prev_sigquit,
        }
    }
}

#[cfg(unix)]
impl Drop for IgnoreSignalsGuard {
    fn drop(&mut self) {
        use nix::sys::signal::{sigaction, Signal};

        if let Some(prev) = self.prev_sigint.take() {
            // SAFETY: restoring a saved disposition only mutates process-wide signal state.
            _ = unsafe { sigaction(Signal::SIGINT, &prev) };
        }
        if let Some(prev) = self.prev_sigquit.take() {
            // SAFETY: see above.
            _ = unsafe { sigaction(Signal::SIGQUIT, &prev) };
        }
    }
}

fn skip_predraw_cursor_hide(live_send_active: bool, has_overlay: bool) -> bool {
    live_send_active && !has_overlay
}

impl App {
    async fn coalesce_if_preview(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        deferred_event: &mut Option<std::io::Result<Event>>,
    ) -> usize {
        if !self
            .home
            .can_coalesce_preview_wheel(mouse.column, mouse.row)
        {
            return 1;
        }
        let stream = self.event_stream.as_mut().expect("event_stream missing");
        let (n, deferred) = coalesce_preview_wheel(
            stream,
            mouse.kind,
            mouse.column,
            mouse.row,
            mouse.modifiers,
            crate::tui::home::PREVIEW_WHEEL_MAX_BATCH,
            PREVIEW_WHEEL_DRAIN_WINDOW,
        )
        .await;
        *deferred_event = deferred;
        n
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.update_status = Some(UpdateStatus::transient(text.into()));
    }

    /// A pull or dismissal message, which keeps a persistent status it covers, such as "Restart
    /// aoe to use the new version", for when it expires.
    fn set_pull_status(&mut self, text: impl Into<String>) {
        let mut status = UpdateStatus::transient(text.into());
        status.beneath = self.update_status.take().and_then(|covered| {
            if covered.expires_at.is_none() {
                Some(Box::new(covered))
            } else {
                covered.beneath
            }
        });
        self.update_status = Some(status);
    }

    fn expire_status(&mut self) {
        if self.update_status.as_ref().is_some_and(|s| s.is_expired()) {
            self.uncover_status();
        }
    }

    /// Ends the status shown, and shows the persistent one it covers, if any.
    fn uncover_status(&mut self) {
        self.update_status = self
            .update_status
            .take()
            .and_then(|s| s.beneath.map(|b| *b));
    }
    /// Printable ASCII or Enter with no modifier other than Shift. Enter is
    /// included so newlines inside a Mosh-stripped paste stay in the burst.
    fn is_burst_candidate(key: &KeyEvent) -> bool {
        let mods = key.modifiers;
        let mods_ok = mods.is_empty() || mods == KeyModifiers::SHIFT;
        if !mods_ok {
            return false;
        }
        match key.code {
            KeyCode::Char(c) => c == ' ' || c.is_ascii_graphic(),
            KeyCode::Enter => true,
            _ => false,
        }
    }

    fn burst_char_for(key: &KeyEvent) -> Option<char> {
        match key.code {
            KeyCode::Char(c) => Some(c),
            KeyCode::Enter => Some('\n'),
            _ => None,
        }
    }

    /// A held key repeats the same event with paste-like timing; keep that on
    /// the normal input path so held `j`/`k` still scroll.
    fn is_auto_repeat_burst(keys: &[KeyEvent]) -> bool {
        let Some(first) = keys.first() else {
            return false;
        };
        keys.iter()
            .skip(1)
            .all(|key| key.code == first.code && key.modifiers == first.modifiers)
    }

    /// Peel a trailing Enter off a burst so it is replayed as Submit rather
    /// than inserted as a literal newline. Embedded newlines stay in the paste.
    fn split_trailing_enter(
        burst_str: &str,
        burst_keys: &[KeyEvent],
    ) -> (String, Option<KeyEvent>) {
        match burst_keys.last() {
            Some(last) if last.code == KeyCode::Enter => {
                let trimmed = burst_str
                    .strip_suffix('\n')
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| burst_str.to_string());
                (trimmed, Some(*last))
            }
            _ => (burst_str.to_string(), None),
        }
    }

    pub fn hyperlink_cells(&self) -> crate::tui::hyperlink::SharedHyperlinks {
        self.home.hyperlink_cells.clone()
    }

    pub(super) fn clipboard_stop_handle(&self) -> super::clipboard::StopHandle {
        self._clipboard.stop_handle()
    }

    pub fn new(
        profile: &str,
        available_tools: AvailableTools,
        suppress_first_run_dialogs: bool,
        mosh_active: bool,
        file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    ) -> Result<Self> {
        let active_profile = if profile.is_empty() {
            None // all-profiles mode
        } else {
            Some(profile.to_string())
        };
        #[cfg(not(test))]
        let home = HomeView::new(active_profile, available_tools, file_watch)?;
        #[cfg(test)]
        let home = HomeView::new_for_test(active_profile, available_tools, file_watch)?;

        let config = Config::load_or_warn();
        // Theme is a global preference, never profile-merged.
        let theme_name = config.effective_theme_name();
        let palette_mode = config.theme_palette_mode();
        let theme = crate::tui::styles::load_theme_with_mode(&theme_name, palette_mode);
        let force_update_check = config.app_state.has_seen_welcome
            && config.app_state.last_seen_version.as_deref() != Some(env!("CARGO_PKG_VERSION"));

        let dismissed_update_version = config.app_state.dismissed_update_version.clone();

        let pull_source = SharedSource::default();
        let dismiss_source = pull_source.clone();
        let mut app = Self {
            home,
            _clipboard: super::clipboard::Executor::new()?,
            tool_detection: None,
            available_tools_rx: None,
            pending_forced_tool_detection: false,
            startup_dialogs_pending: true,
            suppress_first_run_dialogs,
            force_update_check,
            should_quit: false,
            theme,
            theme_name,
            theme_palette_mode: palette_mode,
            needs_redraw: true,
            update_info: None,
            update_rx: None,
            update_status: None,
            update_status_rx: None,
            dismissed_update_version,
            image_update: None,
            pull_image: String::new(),
            cancel_after_start: false,
            pull: PullWatch::default(),
            pull_rx: None,
            pulled_image: None,
            pull_command: None,
            pull_runner: Box::new(move |request, image, flight| {
                run_pull_request(&pull_source, request, image, flight)
            }),
            next_pull_poll: std::time::Instant::now(),
            dismissed_image_digest: None,
            dismiss_runner: Box::new(move |digest| run_dismiss_request(&dismiss_source, digest)),
            dismiss_rx: None,
            drawn_bar: None,
            // Crossterm's stream needs a live event reader, which tests lack.
            event_stream: (!cfg!(test)).then(EventStream::new),
            mouse_captured: crate::tui::mouse_capture_requested(&config.session) && !mosh_active,
            mouse_capture_allowed: crate::tui::mouse_capture_requested(&config.session),
            host_title: super::host_title::HostTitleTracker::default(),
            pending_presentation: None,
            pending_burst_enter: None,
            mosh_active,
            pending_structured_view_open: None,
            pending_operation_retry: None,
            preview_mount_pending: None,
            structured_mount: None,
            structured_mount_failed: None,

            pending_view_switch: None,
            pending_smart_rename: None,
            dashboard_launch: None,
            daemon_restart: None,
            dashboard_stop_request: None,
            dashboard_stop: None,
            pending_install_version: None,
            last_installed_version_in_session: None,
        };
        app.finish_startup_dialogs(false);
        Ok(app)
    }

    fn finish_startup_dialogs(&mut self, detection_finished: bool) -> bool {
        if !self.startup_dialogs_pending || self.home.has_dialog() {
            return false;
        }
        if !detection_finished {
            return false;
        }
        self.startup_dialogs_pending = false;
        let structured_off = crate::session::config::Config::load().is_ok_and(|config| {
            config.acp.structured_view == crate::session::config::StructuredView::Off
        });
        if structured_off && !self.home.available_tools.any_in_profiles() {
            self.home.show_no_agents();
            return true;
        }
        if self.suppress_first_run_dialogs {
            return false;
        }
        self.home.arm_suggested_sessions_tip();
        let app_state = match AppStateConfig::load() {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(target: "tui.startup", %error, "could not read onboarding state; skipping startup dialogs");
                return false;
            }
        };
        let version = env!("CARGO_PKG_VERSION");
        // Finishing or deferring first run on the dashboard ends the welcome too.
        let first_run =
            !app_state.has_seen_welcome && !app_state.setup_finished && !app_state.setup_deferred;
        if first_run {
            self.home.show_welcome();
        } else {
            if app_state.last_seen_version.as_deref() != Some(version) {
                self.home
                    .show_changelog(app_state.last_seen_version.clone());
            }
            // A line on Home, not a dialog, so it can sit under the changelog.
            if !app_state.has_responded_to_telemetry && !crate::telemetry::do_not_track() {
                self.home.ask_telemetry();
            }
            self.home
                .show_setting_notices(app_state.setting_notices.clone());
        }
        // The welcome is marked seen in the local state file once answered, so quitting
        // it brings it back next launch.
        if app_state.last_seen_version.as_deref() != Some(version) {
            if let Err(error) = update_app_state(|state| {
                state.last_seen_version = Some(version.to_string());
            }) {
                tracing::warn!(target: "tui.startup", %error, "failed to persist onboarding state");
            }
        }
        true
    }

    fn spawn_tool_detection(&mut self, force: bool) {
        if self.available_tools_rx.is_some() {
            self.pending_forced_tool_detection |= force;
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.available_tools_rx = Some(rx);
        let cancel = tokio_util::sync::CancellationToken::new();
        let worker_cancel = cancel.clone();
        match std::thread::Builder::new()
            .name("aoe-tool-detection".into())
            .spawn(move || {
                let tools = AvailableTools::detect_cancellable(&worker_cancel, force);
                _ = tx.send(DetectedTools { tools });
            }) {
            Ok(thread) => {
                self.tool_detection = Some(ToolDetection {
                    cancel,
                    thread: Some(thread),
                })
            }
            Err(error) => {
                tracing::warn!(target: "tui.startup", %error, "could not start agent detection")
            }
        }
    }

    fn poll_tool_detection(&mut self) -> bool {
        if let Some(rx) = self.available_tools_rx.as_mut() {
            match rx.try_recv() {
                Ok(DetectedTools { tools }) => {
                    if self.home.no_agents_dialog.is_some() {
                        if tools.any_in_profiles() {
                            self.home.no_agents_dialog = None;
                        } else {
                            self.startup_dialogs_pending = false;
                        }
                    }
                    self.home.set_available_tools(tools);
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return false,
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
            }
            self.available_tools_rx = None;
            self.tool_detection = None;
            if std::mem::take(&mut self.pending_forced_tool_detection) {
                self.spawn_tool_detection(true);
            } else {
                self.finish_startup_dialogs(true);
            }
            return true;
        }
        self.finish_startup_dialogs(true)
    }

    fn sync_mouse_capture(
        &mut self,
        terminal: &mut Terminal<TuiBackend>,
        force: bool,
    ) -> Result<bool> {
        let desired =
            self.mouse_capture_allowed && !self.mosh_active && !self.home.wants_text_selection();
        if !force && desired == self.mouse_captured {
            return Ok(desired);
        }
        if desired {
            crossterm::execute!(terminal.backend_mut(), EnableMouseCapture)?;
        } else {
            crossterm::execute!(terminal.backend_mut(), DisableMouseCapture)?;
        }
        Ok(desired)
    }

    /// Write OSC 0 after the frame, so it can't interleave with OSC 8 runs.
    fn sync_host_title(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<()> {
        let Some(title) = self
            .host_title
            .sync(self.home.host_tab_title, self.home.selected_session_title())
        else {
            return Ok(());
        };
        crossterm::execute!(terminal.backend_mut(), crossterm::terminal::SetTitle(title))?;
        super::host_title::note_emitted();
        Ok(())
    }

    fn handle_home_overlay_click(&mut self, col: u16, row: u16) -> bool {
        self.home.handle_dialog_click(col, row)
            || self.home.handle_sidebar_collapse_click(col, row)
            || self.home.handle_diagnostics_click(col, row)
            || self.home.handle_suggestions_pane_click(col, row)
            || self.home.handle_home_ask_click(col, row)
            || self.home.handle_setting_notice_click(col, row)
    }

    /// Draw inside a synchronized update. The cursor is hidden first so an IME
    /// candidate window isn't dragged by transient cursor moves.
    fn draw(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<()> {
        let mut mouse_capture = None;
        let mut update_bar = None;
        let outcome = super::terminal_output::frame(|redraw| {
            if redraw {
                crate::tui::clear_terminal(terminal)?;
                self.host_title.invalidate();
            }
            mouse_capture = Some(self.sync_mouse_capture(terminal, redraw)?);
            update_bar = self.draw_frame(terminal)?;
            Ok(())
        })?;
        if let Some(frame) = outcome.captured {
            self.pending_presentation = Some(PendingPresentation {
                frame,
                mouse_capture: mouse_capture.expect("captured frame mouse mode"),
                retained: self
                    .home
                    .retained_preview
                    .as_ref()
                    .and_then(|view| view.paint_token()),
                structured: self
                    .home
                    .structured_preview
                    .as_ref()
                    .map(|view| view.interaction_revision()),
                confirmation: self.home.painted_confirmation,
                rows: self.home.painted_rows,
                update_bar,
            });
        }
        let matching = self
            .pending_presentation
            .as_ref()
            .is_some_and(|pending| outcome.presented == Some(pending.frame));
        if matching {
            let pending = self.pending_presentation.take().expect("presented frame");
            self.mouse_captured = pending.mouse_capture;
            self.drawn_bar = pending.update_bar;
            self.home.presentation_ready = match (&pending.retained, &self.home.retained_preview) {
                (Some(revision), Some(view)) => view.matches_paint(*revision),
                (None, None) => true,
                (None, Some(view)) => view.paint_token().is_none(),
                _ => false,
            };
            let structured_matches =
                match (pending.structured, self.home.structured_preview.as_mut()) {
                    (Some(revision), Some(view)) => view.confirm_presentation(revision),
                    (None, None) => true,
                    _ => false,
                };
            self.home.presentation_ready &= structured_matches;
            self.home.acknowledge_confirmation(pending.confirmation);
            self.home.acknowledge_rows(pending.rows);
            if pending.rows.is_some() && !self.home.rows_presented() {
                super::terminal_output::request_frame();
                self.needs_redraw = true;
            }
        } else {
            self.home.invalidate_presentation();
            self.host_title.invalidate();
        }
        if !self.home.presentation_ready {
            self.home.invalidate_presentation();
            super::terminal_output::request_frame();
        }
        #[cfg(debug_assertions)]
        if self.home.presentation_ready
            && (self.home.painted_rows.is_none() || self.home.rows_presented())
        {
            e2e_report_runtime(self.home.runtime_settled());
        }
        Ok(())
    }

    fn draw_frame(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<Option<DrawnBar>> {
        super::draw_rate::note_draw();
        // A visible caret (active embedded view, or live-send without an
        // overlay) strobes if hidden before every redraw.
        let embedded_active = self
            .home
            .structured_preview
            .as_ref()
            .is_some_and(|v| v.is_active());
        let skip_hide = embedded_active
            || skip_predraw_cursor_hide(
                self.home.live_send.is_some(),
                self.home.has_non_live_send_overlay(),
            );
        // Queue, never execute: flushing the opener alone would put the widget
        // build inside the bracket and freeze the display for that time.
        crossterm::queue!(
            terminal.backend_mut(),
            crossterm::terminal::BeginSynchronizedUpdate
        )?;
        let draw_result = (|| -> Result<Option<DrawnBar>> {
            if !skip_hide {
                crossterm::queue!(terminal.backend_mut(), crossterm::cursor::Hide)?;
            }
            let mut bar = None;
            terminal.draw(|frame| bar = self.render(frame))?;
            Ok(bar)
        })();
        let end_result = crossterm::execute!(
            terminal.backend_mut(),
            crossterm::terminal::EndSynchronizedUpdate
        );
        let bar = draw_result?;
        end_result?;
        self.sync_host_title(terminal)?;
        Ok(bar)
    }

    fn admit_terminal_handoff(&mut self) -> Result<Option<super::terminal_output::Suspension>> {
        self.pending_burst_enter = None;
        self.home.invalidate_presentation();
        self.host_title.invalidate();
        let mut suspension = match super::terminal_output::suspend() {
            Ok(suspension) => suspension,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.set_status(
                    "Terminal output is busy; retry after clipboard or screen output finishes.",
                );
                return Ok(None);
            }
            Err(error) => return Err(error).context("admit terminal handoff"),
        };
        self.pending_presentation = None;
        self.drawn_bar = None;
        if !suspension
            .begin_handoff()
            .context("prepare terminal handoff")?
        {
            self.set_status("Terminal output is busy; retry after terminal restoration finishes.");
            return Ok(None);
        }
        self.mouse_captured = false;
        Ok(Some(suspension))
    }

    /// Leave TUI mode, run `f`, and restore it. The event stream is dropped so
    /// children get exclusive stdin.
    fn with_raw_mode_disabled<F, R>(
        &mut self,
        _suspension: super::terminal_output::Suspension,
        f: F,
    ) -> Result<R>
    where
        F: FnOnce() -> R,
    {
        self.pending_presentation = None;
        self.drawn_bar = None;
        self.home.invalidate_presentation();
        crossterm::terminal::disable_raw_mode()?;
        self.event_stream.take();

        #[cfg(unix)]
        let _signals_guard = IgnoreSignalsGuard::new();

        let result = f();

        #[cfg(unix)]
        drop(_signals_guard);

        crossterm::terminal::enable_raw_mode()?;
        self.needs_redraw = true;
        // Attach may have overwritten the host tab via the pane's OSC 0.
        self.host_title.invalidate();

        // Recreated only after raw mode is back, so it isn't born on a cooked tty.
        self.event_stream = Some(EventStream::new());
        #[cfg(debug_assertions)]
        if let Some(path) = std::env::var_os("AOE_E2E_INPUT_BARRIER") {
            let path = std::path::PathBuf::from(path).with_extension("resumed");
            let previous = match std::fs::read_to_string(&path) {
                Ok(value) => value.parse::<u64>()?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error.into()),
            };
            std::fs::write(path, (previous + 1).to_string())?;
        }

        Ok(result)
    }

    /// The browser handoff the welcome asked for, run once the terminal is restored.
    pub(crate) fn take_browser_handoff(&mut self) -> Option<crate::tui::first_run::BrowserHandoff> {
        self.home.take_browser_handoff()
    }

    pub fn show_startup_warning(&mut self, message: &str) {
        // Warnings preempt onboarding dialogs.
        self.home.welcome_dialog = None;
        self.home.changelog_dialog = None;
        tracing::info!(target: "tui.dialog", dialog = "warning", "opening warning dialog");
        self.home.info_dialog = Some(crate::tui::dialogs::InfoDialog::sized_to_fit(
            "Warning", message,
        ));
    }

    pub fn set_theme(&mut self, name: &str) {
        // Theme and color mode are global; reapplying an unchanged theme would
        // force a flickering full clear on every config save.
        let palette_mode = crate::session::config::resolve_theme_palette_mode();
        if !theme_apply_needed(
            (&self.theme_name, self.theme_palette_mode),
            (name, palette_mode),
        ) {
            return;
        }
        self.theme = crate::tui::styles::load_theme_with_mode(name, palette_mode);
        self.theme_name = name.to_string();
        self.theme_palette_mode = palette_mode;
        super::terminal_output::request_redraw();
        self.needs_redraw = true;
    }

    pub(super) async fn run(
        &mut self,
        terminal: &mut Terminal<TuiBackend>,
        startup_runtime: super::StartupRuntime,
    ) -> Result<()> {
        match startup_runtime {
            Ok(prepared) => self.home.connect_runtime_prepared(prepared),
            Err(error) => {
                self.home.set_offline_attention(
                    crate::tui::dialogs::DaemonAttention::Offline,
                    Some(&error.to_string()),
                );
            }
        }
        // Display snapshots are refreshed off the paint thread. Don't warm the
        // cache here: startup must paint before any tmux deadline.
        crate::tmux::spawn_snapshot_poller();

        super::terminal_output::request_redraw();
        self.needs_redraw = false;
        #[cfg(debug_assertions)]
        e2e_render_ack(true)?;
        self.draw(terminal)?;

        self.spawn_tool_detection(false);

        // `None` when checks are off, so enabling them later checks immediately.
        let settings = get_update_settings();
        let mut last_update_check: Option<std::time::Instant> =
            if settings.update_check_mode.is_enabled() {
                self.spawn_update_check();
                Some(std::time::Instant::now())
            } else {
                None
            };

        // Exit cleanly when the terminal is force-quit, preventing PTY slot leaks.
        #[cfg(unix)]
        let (mut sighup, mut sigterm, mut sigint) = {
            use tokio::signal::unix::{signal, SignalKind};
            let hup = signal(SignalKind::hangup());
            let term = signal(SignalKind::terminate());
            let int = signal(SignalKind::interrupt());
            if let Err(ref e) = hup {
                tracing::warn!(target: "tui.input", "Failed to register SIGHUP handler: {}", e);
            }
            if let Err(ref e) = term {
                tracing::warn!(target: "tui.input", "Failed to register SIGTERM handler: {}", e);
            }
            if let Err(ref e) = int {
                tracing::warn!(target: "tui.input", "Failed to register SIGINT handler: {}", e);
            }
            (hup.ok(), term.ok(), int.ok())
        };

        // 33ms (~30fps): 16ms tore on terminals without synchronized update.
        let mut refresh_interval = tokio::time::interval(Duration::from_millis(33));
        refresh_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // One extra refresh ~15ms after a live-send key catches the agent's echo.
        let mut last_live_key_at: Option<std::time::Instant> = None;
        const POST_KEY_WAKE_DELAY: Duration = Duration::from_millis(15);
        // Skip ticker refreshes right after another refresh to avoid tearing.
        let mut last_refresh_at: Option<std::time::Instant> = None;
        const REFRESH_COOLDOWN: Duration = Duration::from_millis(15);
        let mut last_metrics_sample = std::time::Instant::now();
        let mut last_disk_refresh = std::time::Instant::now();
        let mut full_heartbeat_deferred = false;
        let mut last_spinner_redraw = std::time::Instant::now();
        let mut last_heartbeat = std::time::Instant::now();
        let mut last_presence_refresh = std::time::Instant::now();
        let mut last_serve_probe = std::time::Instant::now();
        let mut last_update_eval = std::time::Instant::now();
        const DISK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
        const METRICS_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
        // Fastest spinner (breathe) changes every 180ms.
        const SPINNER_REDRAW_INTERVAL: Duration = Duration::from_millis(120);
        const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
        const PRESENCE_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
        const SERVE_PROBE_INTERVAL: Duration = Duration::from_secs(2);
        // Wider than the heartbeat so missed beats do not drop an instance.
        const PRESENCE_FRESH_WINDOW: Duration = Duration::from_secs(30);

        crate::session::write_tui_heartbeat();
        crate::session::write_tui_activity();
        self.home.active_tui_count = crate::session::count_active_tuis(PRESENCE_FRESH_WINDOW);
        self.home.request_serve_probe();

        // Telemetry is opt-in; sends are detached and swallow errors.
        let telemetry_seen_interval = crate::telemetry::snapshot_interval();
        crate::telemetry::spawn_process_start(crate::telemetry::Surface::Tui);
        crate::tui::telemetry::report_seen();
        let mut last_telemetry_seen = std::time::Instant::now();
        // Previous iteration's deadline; a `continue` path can skip its repaint.
        let mut unpainted_deadline: Option<std::time::Instant> = None;
        // Preserves a non-matching event (or I/O error) read while coalescing a wheel burst.
        let mut deferred_event: Option<std::io::Result<Event>> = None;

        loop {
            // Paint the redraw now: clearing alone leaves a blank screen until the
            // next event arrives, which never comes while the loop is parked.
            if self.needs_redraw {
                self.needs_redraw = false;
                self.draw(terminal)?;
            }

            self.finish_burst_enter(terminal).await?;

            let post_key_deadline = last_live_key_at.map(|t| t + POST_KEY_WAKE_DELAY);
            let mut woke_via_post_key = false;
            // The capture worker notifies on changed pane content.
            let preview_wake = self.home.preview_wake.clone();
            let mut woke_via_preview = false;

            // True for a preview too: it streams into the pane.
            let embedded_mounted = self.home.structured_preview.is_some();
            let mut embedded_deadline = self
                .home
                .structured_preview
                .as_ref()
                .and_then(|v| v.next_deadline());

            if unpainted_deadline.is_some_and(|d| d <= std::time::Instant::now()) {
                if let Some(view) = self.home.structured_preview.as_mut() {
                    view.tick();
                }
                self.draw(terminal)?;
                embedded_deadline = self
                    .home
                    .structured_preview
                    .as_ref()
                    .and_then(|v| v.next_deadline());
            }
            unpainted_deadline = embedded_deadline;

            tokio::select! {
                event = async {
                    match deferred_event.take() {
                        Some(res) => Some(res),
                        None => self.event_stream.as_mut().expect("event_stream missing").next().await,
                    }
                } => {
                    if let Some(Ok(event)) = &event {
                        self.cancel_burst_enter_on_input(event);
                    } else {
                        self.pending_burst_enter = None;
                    }
                    // Keys reach the view before the next draw, so no dialog is promoted here.
                    if self.home.apply_session_feed_before_input() {
                        self.needs_redraw = true;
                    }
                    self.home.enforce_trash_read_only();
                    if self.home.selected_is_trashed() {
                        self.close_embedded_structured();
                    }
                    if self.home.sidebar_source != crate::tui::session_feed::SidebarSource::Daemon
                        && self.home.serve_view.is_none() {
                        match event {
                            Some(Ok(Event::Key(key)))
                                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                                #[cfg(debug_assertions)]
                                if key.code == KeyCode::F(12) && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
                                    self.acknowledge_e2e_input(terminal)?;
                                    continue;
                                }
                                if self.handle_runtime_gate_key(key) {
                                    break;
                                }
                            }
                            Some(Ok(Event::Resize(_, _))) => self.home.invalidate_rows(),
                            Some(Err(error)) => {
                                tracing::info!(target: "tui.input", "Terminal event stream error, exiting: {}", error);
                                self.should_quit = true;
                                break;
                            }
                            None => {
                                self.should_quit = true;
                                break;
                            }
                            _ => continue,
                        }
                        self.draw(terminal)?;
                        continue;
                    }
                    match event {
                        Some(Ok(Event::Key(key))) => {
                            // Terminals reporting releases would double-fire every handler.
                            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                                continue;
                            }
                            crate::session::write_tui_activity();
                            // Mosh strips bracketed-paste markers, so pasted text
                            // arrives as individual keys that would fire shortcuts.
                            // Only for surfaces that accept pastes; others would
                            // strand the text in `pending_paste`.
                            if self.home.wants_paste_burst() && Self::is_burst_candidate(&key) {
                                let first_char = Self::burst_char_for(&key)
                                    .expect("is_burst_candidate guarantees burst_char_for returns Some");
                                let mut burst_str = String::new();
                                burst_str.push(first_char);
                                let mut burst_keys: Vec<KeyEvent> = vec![key];
                                let mut deferred: Option<Event> = None;
                                let mut burst_error = None;
                                loop {
                                    let next = tokio::time::timeout(
                                        Duration::from_millis(PASTE_BURST_INTER_KEY_MS),
                                        self.event_stream.as_mut().expect("event_stream missing").next(),
                                    ).await;
                                    match next {
                                        Ok(Some(Ok(Event::Key(k))))
                                            if !matches!(
                                                k.kind,
                                                KeyEventKind::Press | KeyEventKind::Repeat
                                            ) => {}
                                        Ok(Some(Ok(Event::Key(k)))) if Self::is_burst_candidate(&k) => {
                                            if let Some(c) = Self::burst_char_for(&k) {
                                                burst_str.push(c);
                                                burst_keys.push(k);
                                            }
                                        }
                                        Ok(Some(Ok(other))) => {
                                            deferred = Some(other);
                                            break;
                                        }
                                        Ok(Some(Err(error))) => {
                                            burst_error = Some(error);
                                            break;
                                        }
                                        _ => break,
                                    }
                                }
                                if burst_keys.len() >= PASTE_BURST_MIN_LEN
                                    && !Self::is_auto_repeat_burst(&burst_keys)
                                {
                                    let (paste_text, trailing_enter) =
                                        Self::split_trailing_enter(&burst_str, &burst_keys);
                                    if !paste_text.is_empty() {
                                        tracing::debug!(target: "tui.input",
                                            "paste-burst: routed {} chars via handle_paste (chars={:?})",
                                            paste_text.len(), paste_text
                                        );
                                    }
                                    self.route_paste_burst(&paste_text, trailing_enter, terminal)
                                        .await?;
                                } else {
                                    for k in burst_keys {
                                        self.handle_key(k, terminal).await?;
                                        if self.should_quit { break; }
                                    }
                                }
                                if !self.should_quit {
                                    if let Some(evt) = deferred {
                                        self.cancel_burst_enter_on_input(&evt);
                                        match evt {
                                            Event::Key(k) => { self.handle_key(k, terminal).await?; }
                                            Event::Paste(text) => { self.route_pasted_text(&text).await; }
                                            Event::Resize(_, _) => {
                                                self.home.invalidate_rows();
                                                self.home.invalidate_presentation();
                                                self.needs_redraw = true;
                                                super::terminal_output::request_redraw();
                                            }
                                            Event::Mouse(mouse) => {
                                                if self.home.finish_preview_mouse_release(mouse)
                                                    || !self.home.presentation_ready
                                                { continue; }
                                                let hit_list = self.home.hit_list(mouse.column, mouse.row);
                                                let hit_preview = self.home.hit_preview(mouse.column, mouse.row);
                                                let hit_diff = self.home.is_diff_open()
                                                    && self.home.hit_diff(mouse.column, mouse.row);
                                                let hit_scroll_target = hit_diff
                                                    || hit_list
                                                    || hit_preview
                                                    || self.home.owns_wheel();
                                                match mouse.kind {
                                                    MouseEventKind::ScrollUp if hit_scroll_target => { self.home.handle_scroll_up(mouse.column, mouse.row); }
                                                    MouseEventKind::ScrollDown if hit_scroll_target => { self.home.handle_scroll_down(mouse.column, mouse.row); }
                                                    // Mid-burst a click selects and enters or
                                                    // leaves live mode; opening a structured
                                                    // view would race the draining keys.
                                                    MouseEventKind::Down(MouseButton::Left) => {
                                                        let _ = self.home.leave_live_on_click_away(mouse.column, mouse.row);
                                                        // As on the normal path, a press on a link is not a focus.
                                                        if self.home.preview_link_at(mouse.column, mouse.row).is_none() {
                                                            let _ = self.home.track_pane_press(
                                                                mouse.kind,
                                                                mouse.modifiers,
                                                                mouse.column,
                                                                mouse.row,
                                                            );
                                                        }
                                                        if self.home.handle_context_menu_click(mouse.column, mouse.row)
                                                            || self.handle_home_overlay_click(mouse.column, mouse.row)
                                                        {
                                                        } else if self.home.handle_tips_badge_click(mouse.column, mouse.row)
                                                            || self.home.handle_web_link_click(mouse.column, mouse.row)
                                                        {
                                                            let _ = self.home.clear_preview_selection();
                                                        } else if hit_list {
                                                            if let Some(action @ Action::EnterLiveSend(_)) =
                                                                self.home.handle_click(mouse.column, mouse.row)
                                                            {
                                                                self.execute_action(action, terminal)?;
                                                            }
                                                        }
                                                    }
                                                    MouseEventKind::Drag(_) => { let _ = self.home.track_pane_press(mouse.kind, mouse.modifiers, mouse.column, mouse.row); }
                                                    MouseEventKind::Up(MouseButton::Left) => { self.focus_pressed_pane(mouse.column, mouse.row); }
                                                    MouseEventKind::Down(MouseButton::Right) if hit_list => { self.home.handle_right_click(mouse.column, mouse.row); }
                                                    MouseEventKind::Moved => { self.home.handle_hover(mouse.column, mouse.row); }
                                                    _ => {}
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                if let Some(error) = burst_error {
                                    tracing::info!(target: "tui.input", "Terminal event stream error, exiting: {}", error);
                                    self.should_quit = true;
                                }

                                if !self.needs_redraw {
                                    self.draw(terminal)?;
                                }
                                if self.should_quit {
                                    break;
                                }
                                continue;
                            }

                            self.handle_key(key, terminal).await?;

                            let live_after = self.home.live_send.is_some();
                            if live_after {
                                last_live_key_at = Some(std::time::Instant::now());
                            }

                            // In live-send the key has not reached tmux yet; the
                            // post-key wake paints the echo instead.
                            if !self.needs_redraw && !live_after {
                                self.draw(terminal)?;
                            }

                            if self.should_quit {
                                break;
                            }
                            continue;
                        }
                        Some(Ok(Event::Mouse(mouse))) => {
                            if !self.home.presentation_ready {
                                if !self.home.finish_preview_mouse_release(mouse)
                                    && matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left))
                                {
                                    self.home.handle_drag_end();
                                }
                                continue;
                            }
                            if !matches!(mouse.kind, MouseEventKind::Moved) {
                                crate::session::write_tui_activity();
                            }
                            let ended_hover = matches!(mouse.kind, MouseEventKind::Down(_))
                                && self.home.press_ends_hover_preview();
                            if ended_hover {
                                self.draw(terminal)?;
                            }
                            // Only the wheel and clicks that enter or leave the
                            // pane are claimed; drags and double-clicks go through
                            // home like terminal previews.
                                let in_pane = self.over_structured_view(mouse.column, mouse.row);
                                if in_pane
                                    && matches!(
                                        mouse.kind,
                                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                                    )
                                {
                                    self.route_structured_event(Event::Mouse(mouse)).await;
                                    if !self.needs_redraw {
                                        self.draw(terminal)?;
                                    }
                                    continue;
                                }
                                let active = self
                                    .home
                                    .structured_preview
                                    .as_ref()
                                    .is_some_and(|v| v.is_active());
                                if active
                                    && !in_pane
                                    && matches!(
                                        mouse.kind,
                                        MouseEventKind::Down(MouseButton::Left)
                                            | MouseEventKind::Down(MouseButton::Right)
                                    )
                                {
                                    if let Some(v) = self.home.structured_preview.as_mut() {
                                        v.deactivate();
                                    }
                                }
                                if active
                                    && in_pane
                                    && matches!(
                                        mouse.kind,
                                        MouseEventKind::Down(MouseButton::Left)
                                    )
                                    && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                                {
                                    self.route_structured_event(Event::Mouse(mouse)).await;
                                    if !self.needs_redraw {
                                        self.draw(terminal)?;
                                    }
                                    continue;
                                }
                            // Not drawn before the press is routed: the Home footer would
                            // put its buttons under the pointer.
                            let left_live =
                                matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                                    && self
                                        .home
                                        .leave_live_on_click_away(mouse.column, mouse.row);
                            // Footer buttons replay their shortcut. Returns None
                            // while an overlay is open.
                            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                                if let Some(key) =
                                    self.home.footer_button_at(mouse.column, mouse.row)
                                {
                                    let _ = self.home.clear_preview_selection();
                                    self.handle_key(key, terminal).await?;
                                    if !self.needs_redraw {
                                        self.draw(terminal)?;
                                    }
                                    if self.should_quit {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            // Checked before forwarding so the agent doesn't swallow the second press.
                            if let Some(action) = self.home.preview_double_click_action(
                                mouse.kind,
                                mouse.modifiers,
                                mouse.column,
                                mouse.row,
                            ) {
                                let _ = self.home.clear_preview_selection();
                                self.execute_action(action, terminal)?;
                                self.drain_pending_session_actions().await?;
                                if self.should_quit {
                                    break;
                                }
                                if !self.needs_redraw {
                                    self.draw(terminal)?;
                                }
                                continue;
                            }
                            // aoe captures the mouse, so the host terminal can't
                            // open links. Shift keeps aoe out of the way.
                            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                                && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                            {
                                if let Some(url) =
                                    self.home.preview_link_at(mouse.column, mouse.row)
                                {
                                    // Say what happened either way, and never claim
                                    // an open that did not happen: when no browser
                                    // the user could see is reachable, the
                                    // clipboard still reaches their machine.
                                    let status = match open_url(&url) {
                                        Ok(()) => format!("opened {url}"),
                                        Err(e) => {
                                            let copy =
                                                crate::tui::clipboard::copy_to_clipboard(&url);
                                            format!("{e}; {copy}")
                                        }
                                    };
                                    self.home.flash_status(status);
                                    let _ = self.home.clear_preview_selection();
                                    // Otherwise clicking the link again counts as a double-click.
                                    self.home.forget_preview_click();
                                    self.draw(terminal)?;
                                    continue;
                                }
                            }
                            // Mouse-tracking agents get presses and drags as if
                            // attached; Shift falls through to aoe's selection.
                            // The click that focuses a pane is not for its program.
                            let focusing = self.home.track_pane_press(
                                mouse.kind,
                                mouse.modifiers,
                                mouse.column,
                                mouse.row,
                            );
                            // Pressed on the hovered row's preview, not on the pane drawn since.
                            if ended_hover {
                                self.home.forget_pane_press();
                                self.home.forget_preview_click();
                            }
                            if !focusing
                                && self.home.forward_mouse_to_preview(
                                    mouse.kind,
                                    mouse.modifiers,
                                    mouse.column,
                                    mouse.row,
                                )
                            {
                                if !self.needs_redraw {
                                    self.draw(terminal)?;
                                }
                                continue;
                            }
                            let hit_list = self.home.hit_list(mouse.column, mouse.row);
                            let hit_preview = self.home.hit_preview(mouse.column, mouse.row);
                            let hit_diff = self.home.is_diff_open()
                                && self.home.hit_diff(mouse.column, mouse.row);
                            // Full-screen overlays cover the stale list/preview rects.
                            let hit_scroll_target = hit_diff
                                || hit_list
                                || hit_preview
                                || self.home.owns_wheel();
                            // Left-click priority: context menu, dialog (the diff
                            // view included), sidebar toggle, diagnostics, tips
                            // badge, drag start, list row.
                            let click_action = if matches!(
                                mouse.kind,
                                MouseEventKind::Down(MouseButton::Left)
                            ) {
                                if self
                                    .home
                                    .handle_context_menu_click(mouse.column, mouse.row)
                                {
                                    self.draw(terminal)?;
                                    None
                                } else if self.handle_home_overlay_click(mouse.column, mouse.row)
                                    || self.home.handle_tips_badge_click(mouse.column, mouse.row)
                                    || self.home.handle_web_link_click(mouse.column, mouse.row)
                                {
                                    let _ = self.home.clear_preview_selection();
                                    self.draw(terminal)?;
                                    None
                                } else if self
                                    .home
                                    .handle_drag_start(mouse.column, mouse.row)
                                {
                                    // A divider drag drops an unrelated highlight.
                                    if !self.home.is_preview_select_dragging() {
                                        let _ = self.home.clear_preview_selection();
                                    }
                                    None
                                } else if hit_list {
                                    let _ = self.home.clear_preview_selection();
                                    let action = self
                                        .home
                                        .handle_click(mouse.column, mouse.row);
                                    self.draw(terminal)?;
                                    action
                                } else if self.home.clear_preview_selection() || left_live {
                                    self.draw(terminal)?;
                                    None
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let handled = match mouse.kind {
                                MouseEventKind::ScrollUp if hit_scroll_target => {
                                    let count = self
                                        .coalesce_if_preview(mouse, &mut deferred_event)
                                        .await;
                                    self.home
                                        .handle_scroll_up_n(mouse.column, mouse.row, count)
                                }
                                MouseEventKind::ScrollDown if hit_scroll_target => {
                                    let count = self
                                        .coalesce_if_preview(mouse, &mut deferred_event)
                                        .await;
                                    self.home
                                        .handle_scroll_down_n(mouse.column, mouse.row, count)
                                }
                                MouseEventKind::Drag(MouseButton::Left) => {
                                    self.home.handle_drag_move(mouse.column, mouse.row)
                                }
                                MouseEventKind::Up(MouseButton::Left) => {
                                    let dragged = self.home.handle_drag_end();
                                    self.focus_pressed_pane(mouse.column, mouse.row) || dragged
                                }
                                MouseEventKind::Down(MouseButton::Right) if hit_list => {
                                    self.home.handle_right_click(mouse.column, mouse.row)
                                }
                                // Unguarded so hover clears when leaving the list.
                                MouseEventKind::Moved => {
                                    // Agents with hover tracking see bare motion too.
                                    self.home
                                        .forward_hover_to_preview(mouse.column, mouse.row);
                                    let mut changed =
                                        self.home.handle_hover(mouse.column, mouse.row);
                                    changed |= self
                                        .home
                                        .update_hovered_link(mouse.column, mouse.row);
                                    if hit_diff {
                                        changed |= self
                                            .home
                                            .handle_diff_hover(mouse.column, mouse.row);
                                    }
                                    if let Some(view) = self.home.structured_preview.as_mut() {
                                        changed |= view.handle_hover(mouse.column, mouse.row);
                                    }
                                    changed
                                }
                                _ => false,
                            };
                            let copy = self.home.take_preview_copy_text();
                            if handled {
                                self.draw(terminal)?;
                            }
                            if let Some(text) = copy {
                                let message = crate::tui::clipboard::copy_to_clipboard(&text);
                                self.home.flash_status(message);
                            }
                            if let Some(action) = click_action {
                                self.execute_action(action, terminal)?;
                                self.drain_pending_session_actions().await?;
                            }
                            // Actions stashed by dialog button clicks.
                            if let Some(action) = self.home.pending_dialog_click_action.take() {
                                self.execute_action(action, terminal)?;
                                self.drain_pending_session_actions().await?;
                                if let Some(session_id) = self.pending_structured_view_open.take() {
                                    self.open_structured_view(&session_id).await?;
                                }
                                if let Some(session_id) = self.pending_view_switch.take() {
                                    self.perform_view_switch(&session_id, terminal).await?;
                                }
                                if let Some(session_id) = self.pending_smart_rename.take() {
                                    self.perform_smart_rename(&session_id);
                                }
                            }
                            continue;
                        }
                        Some(Ok(Event::Paste(text))) => {
                            crate::session::write_tui_activity();
                            self.route_pasted_text(&text).await;

                            self.draw(terminal)?;

                            continue;
                        }
                        Some(Ok(Event::Resize(_, _))) => {
                            self.home.invalidate_rows();
                            self.draw(terminal)?;
                            continue;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => {
                            tracing::info!(target: "tui.input", "Terminal event stream error, exiting: {}", e);
                            self.should_quit = true;
                            break;
                        }
                        None => {
                            tracing::info!(target: "tui.input", "Terminal event stream ended (EOF), exiting");
                            self.should_quit = true;
                            break;
                        }
                    }
                }
                // `next_event` is cancel-safe; the apply runs in the arm body.
                ev = async {
                        self.home.structured_preview
                            .as_mut()
                            .expect("guarded by embedded_mounted")
                            .next_event()
                            .await
                }, if embedded_mounted => {
                        if let Some(view) = self.home.structured_preview.as_mut() {
                            view.apply_event(ev).await;
                        }
                        self.draw(terminal)?;
                }
                _ = refresh_interval.tick() => {}
                _ = async {
                    match embedded_deadline {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = preview_wake.notified() => {
                    woke_via_preview = true;
                }
                _ = async {
                    match post_key_deadline {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    woke_via_post_key = true;
                    last_live_key_at = None;
                }
                _ = async {
                    #[cfg(unix)]
                    match sighup {
                        Some(ref mut s) => { s.recv().await; }
                        None => { std::future::pending::<()>().await; }
                    }
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => {
                    tracing::info!(target: "tui.input", "Received SIGHUP, exiting");
                    self.should_quit = true;
                    break;
                }
                _ = async {
                    #[cfg(unix)]
                    match sigterm {
                        Some(ref mut s) => { s.recv().await; }
                        None => { std::future::pending::<()>().await; }
                    }
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => {
                    tracing::info!(target: "tui.input", "Received SIGTERM, exiting");
                    self.should_quit = true;
                    break;
                }
                _ = async {
                    #[cfg(unix)]
                    match sigint {
                        Some(ref mut s) => { s.recv().await; }
                        None => { std::future::pending::<()>().await; }
                    }
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => {
                    tracing::info!(target: "tui.input", "Received SIGINT, exiting");
                    self.should_quit = true;
                    break;
                }
            }

            let mut refresh_needed = super::terminal_output::needs_redraw();
            let mut needs_full_refresh = false;

            needs_full_refresh |= self.home.expire_status_flash();
            if let Some((ticket, message)) = self._clipboard.feedback() {
                self.home.clipboard_feedback(ticket, message);
                refresh_needed = true;
            }
            if self.home.expire_superseded_path_copy() {
                refresh_needed = true;
            }

            // Drag scrolling uses diffed repaint, not a full terminal clear.
            needs_full_refresh |= self.home.tick_preview_autoscroll();
            needs_full_refresh |= self.home.tick_hover_preview(std::time::Instant::now());
            needs_full_refresh |= self.home.tick_palette_search(std::time::Instant::now());
            if self.home.tick_unread_dwell(std::time::Instant::now()) {
                refresh_needed = true;
            }
            needs_full_refresh |= self.poll_tool_detection();
            let banners = self.poll_banners();
            if banners.clear {
                self.needs_redraw = true;
                needs_full_refresh = true;
            }
            needs_full_refresh |= banners.repaint;

            self.home.request_plugin_ui_refresh();

            if last_metrics_sample.elapsed() >= METRICS_SAMPLE_INTERVAL {
                self.home.request_metrics_refresh();
                last_metrics_sample = std::time::Instant::now();
            }

            if self.home.apply_metrics_updates() {
                refresh_needed = true;
            }

            if self.home.apply_plugin_ui_updates() {
                needs_full_refresh = true;
            }

            needs_full_refresh |= self.home.apply_session_feed();
            needs_full_refresh |= self.home.poll_diff();
            needs_full_refresh |= self.poll_dashboard_launch();
            needs_full_refresh |= self.poll_dashboard_stop();
            needs_full_refresh |= self.poll_daemon_restart();
            let had_native_error = self.home.info_dialog.is_some();
            if let Some(ready) = self.home.take_native_attachment() {
                use crate::tui::home::panes::PaneIntent;
                match ready.intent {
                    PaneIntent::Preview => self.needs_redraw = true,
                    PaneIntent::Attach => self.attach_native_target(ready)?,
                    PaneIntent::LiveSend(target) | PaneIntent::Focus(target) => {
                        // The toast that covered the revive settles with the
                        // receipt, exactly as the blocking path used to.
                        self.update_status = None;
                        match self.home.enter_live_send_with(
                            &ready.id,
                            &ready.tmux_name,
                            target,
                            ready.lease,
                            ready.recovery.map(|target| target.identity),
                            ready.input_pane,
                        ) {
                            Ok(()) => self.draw(terminal)?,
                            Err(()) => self.draw(terminal)?,
                        }
                    }
                    PaneIntent::Send { message, target } => {
                        self.update_status = None;
                        self.home.finish_send(
                            &ready.id,
                            &ready.tmux_name,
                            target,
                            &message,
                            &ready.lease,
                            ready.recovery.as_ref(),
                        );
                    }
                }
                needs_full_refresh = true;
            }
            if let Some(opened) = self.home.take_plugin_page() {
                use crate::tui::home::plugin_pages::PageOpened;
                if let PageOpened::Attach {
                    tmux_name,
                    input_pane,
                    lease,
                } = opened
                {
                    self.attach_tmux(&tmux_name, input_pane, lease, None)?;
                }
                needs_full_refresh = true;
            }
            self.deliver_held_input(terminal).await?;
            needs_full_refresh |= !had_native_error && self.home.info_dialog.is_some();
            needs_full_refresh |= self.home.apply_structured_approval_results();

            needs_full_refresh |= self.home.apply_restart_results();
            needs_full_refresh |= self.home.apply_suggestions_results();

            needs_full_refresh |= self.home.poll_store_move();

            let created_attach = self
                .home
                .apply_creation_results()
                .or_else(|| self.home.take_created_attach());
            if let Some(session_id) = created_attach {
                self.dispatch_new_session_attach(&session_id, terminal)?;
                self.drain_pending_session_actions().await?;
                needs_full_refresh = true;
            }

            needs_full_refresh |= self.home.tick_dialog();
            if self.home.pending_dashboard_launch.is_some() {
                self.start_dashboard_launch();
            }
            needs_full_refresh |= self.home.tick_settings_status();
            needs_full_refresh |= self.home.tick_opener();
            if self
                .home
                .config_watch
                .link_policy_dirty
                .swap(false, std::sync::atomic::Ordering::Acquire)
            {
                needs_full_refresh |= self.home.refresh_link_policy();
            }

            // Full/config reloads stay deferred during live-send to preserve input
            // policy and mouse-capture state.
            let live_idle = self.home.live_send.is_none();
            if take_config_refresh_kick(live_idle, &self.home.config_watch.dirty) {
                let result = self.home.try_refresh_from_config_watcher();
                handle_tick_reload_config(result, &mut self.home.reload_failure_state);
                if let Some(theme_name) = self.home.take_pending_watcher_theme() {
                    self.set_theme(&theme_name);
                }
                needs_full_refresh = true;
            }

            let heartbeat_due = last_disk_refresh.elapsed() >= DISK_REFRESH_INTERVAL;
            let refresh_plan =
                self.plan_tick_disk_refresh(live_idle, heartbeat_due, full_heartbeat_deferred);
            full_heartbeat_deferred = refresh_plan.full_heartbeat_deferred;

            match refresh_plan.decision {
                DiskRefreshDecision::FullHeartbeat => {
                    self.home.reload();
                    let profile = self.home.active_profile.as_deref().unwrap_or("default");
                    let mouse_capture_allowed = crate::session::resolve_config(profile)
                        .map(|c| crate::tui::mouse_capture_requested(&c.session))
                        .unwrap_or(self.mouse_capture_allowed);
                    if mouse_capture_allowed != self.mouse_capture_allowed {
                        self.mouse_capture_allowed = mouse_capture_allowed;
                        self.needs_redraw = true;
                    }
                    last_disk_refresh = std::time::Instant::now();
                    needs_full_refresh = true;
                }
                DiskRefreshDecision::StorageOnly => {
                    self.home.reload_storage_only();
                    if heartbeat_due {
                        last_disk_refresh = std::time::Instant::now();
                    }
                    needs_full_refresh = true;
                }
                DiskRefreshDecision::None => {}
            }

            needs_full_refresh |= self.home.try_present_reload_failure_dialog();
            needs_full_refresh |= self.home.try_clear_recovered_reload_dialog();
            needs_full_refresh |= self.home.poll_live_send_takeover();
            needs_full_refresh |= self.home.try_present_shortcut_bar_tip();

            if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
                crate::session::write_tui_heartbeat();
                last_heartbeat = std::time::Instant::now();
            }

            match crate::tui::telemetry::take_consent_outcome() {
                Some(crate::tui::telemetry::ConsentOutcome::Saved) => {
                    if let Some(view) = self.home.settings_view.as_mut() {
                        view.consent_saved();
                    }
                    needs_full_refresh = true;
                }
                Some(crate::tui::telemetry::ConsentOutcome::NotSaved(failure)) => {
                    if let Some(view) = self.home.settings_view.as_mut() {
                        view.consent_not_saved(failure.clone());
                    }
                    self.set_status(failure);
                    needs_full_refresh = true;
                }
                None => {}
            }

            if last_telemetry_seen.elapsed() >= telemetry_seen_interval {
                last_telemetry_seen = std::time::Instant::now();
                crate::tui::telemetry::report_seen();
            }

            let serve_probe_due = last_serve_probe.elapsed() >= SERVE_PROBE_INTERVAL;
            if serve_probe_due {
                last_serve_probe = std::time::Instant::now();
            }
            refresh_needed |= self.home.tick_serve_probe(serve_probe_due);

            if last_presence_refresh.elapsed() >= PRESENCE_REFRESH_INTERVAL {
                last_presence_refresh = std::time::Instant::now();
                let count = crate::session::count_active_tuis(PRESENCE_FRESH_WINDOW);
                if count != self.home.active_tui_count {
                    self.home.active_tui_count = count;
                    refresh_needed = true;
                }
            }

            if last_update_eval.elapsed() >= UPDATE_CHECK_THROTTLE_GAP {
                last_update_eval = std::time::Instant::now();
                let settings = get_update_settings();
                if should_spawn_periodic_update_check(
                    last_update_check.map(|t| t.elapsed()),
                    PERIODIC_RECHECK_INTERVAL,
                    self.update_rx.is_some(),
                    settings.update_check_mode.is_enabled(),
                ) {
                    self.spawn_update_check();
                    last_update_check = Some(std::time::Instant::now());
                }
            }

            self.schedule_pull_poll(std::time::Instant::now());

            // Spinners live in the sidebar and the pull line, which live-send users aren't
            // watching.
            if last_spinner_redraw.elapsed() >= SPINNER_REDRAW_INTERVAL
                && (self.home.has_animated_sessions() || self.pull.running())
                && self.home.live_send.is_none()
            {
                last_spinner_redraw = std::time::Instant::now();
                needs_full_refresh = true;
            }

            needs_full_refresh |= self.reconcile_structured_preview();
            needs_full_refresh |= self.poll_structured_mount();
            self.drain_structured_paste().await;

            if let Some(view) = self.home.structured_preview.as_mut() {
                // Another arm can win while the deadline has also elapsed; paint it once.
                let deadline_elapsed =
                    embedded_deadline.is_some_and(|d| d <= std::time::Instant::now());
                needs_full_refresh |= view.tick() || deadline_elapsed;
            }

            // Live-send refreshes on every tick; preview wakes carry changed content.
            refresh_needed |= needs_full_refresh
                || self.home.live_send.is_some()
                || woke_via_post_key
                || woke_via_preview;

            if refresh_needed
                && self.home.live_send.is_some()
                && !woke_via_post_key
                && !woke_via_preview
                && !needs_full_refresh
                && last_refresh_at.is_some_and(|t| t.elapsed() < REFRESH_COOLDOWN)
            {
                refresh_needed = false;
            }

            if refresh_needed {
                self.draw(terminal)?;
                last_refresh_at = Some(std::time::Instant::now());
            }

            if self.should_quit {
                break;
            }
        }

        self.home.serve_view = None;
        self.home.serve_jobs.shutdown();
        self.tool_detection = None;
        self.home.apply_restart_results();
        self.home.cleanup_pending_creation().await;

        Ok(())
    }

    fn render(&mut self, frame: &mut Frame) -> Option<DrawnBar> {
        let start = std::time::Instant::now();
        self.expire_status();
        let live = self.home.store_move_status_line();
        // The cancel prompt draws over every line, and leaves the status it covers in place.
        let bar = if self.pull.cancel_prompt(std::time::Instant::now()) {
            Some(UpdateBar::CancelPrompt)
        } else {
            UpdateBar::pick(
                self.update_status.as_ref().map(|s| s.text.as_str()),
                self.pull.line(),
                live.as_deref(),
                self.update_info.as_ref(),
                self.image_update.as_ref(),
                self.pull.holds_line(),
            )
        };
        self.home.hidden_pull = self.pull.hidden_progress().copied();
        // Reset so a frame that skips the preview path reports zero.
        self.home.preview_timings = Default::default();
        self.home.render(frame, frame.area(), &self.theme, bar);
        // Sampled: only frames over the 16ms budget and live-send frames.
        let elapsed = start.elapsed();
        let in_live = self.home.live_send.is_some();
        if (elapsed.as_millis() > 16 || in_live)
            && tracing::enabled!(target: "tui.render", tracing::Level::TRACE)
        {
            let timings = self.home.preview_timings;
            tracing::trace!(
                target: "tui.render",
                frame_ms = elapsed.as_millis() as u64,
                frame_us = elapsed.as_micros() as u64,
                preview_apply_us = timings.apply.as_micros() as u64,
                parse_us = timings.parse.as_micros() as u64,
                live = in_live,
                width = frame.area().width,
                height = frame.area().height,
                "render frame sample",
            );
        }
        bar.filter(|_| self.home.update_bar_drawn)
            .map(|bar| DrawnBar::drawn(bar, self.pull.line_id()))
    }

    /// Callers gate on the check mode and on no check being in flight.
    fn spawn_update_check(&mut self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.update_rx = Some(rx);
        let force = std::mem::take(&mut self.force_update_check);
        tokio::spawn(async move {
            let version = env!("CARGO_PKG_VERSION");
            let mut result = check_for_update(version, force).await;
            // Homebrew formulas lag releases; hide the banner until `brew upgrade` can act.
            if let Ok(info) = &mut result {
                if info.available {
                    let target = info.latest_version.clone();
                    let actionable = tokio::task::spawn_blocking(move || {
                        crate::update::install::install_method_supports_target(&target)
                    })
                    .await
                    .unwrap_or(true);
                    if !actionable {
                        info.available = false;
                    }
                }
            }
            _ = tx.send(result);
        });
    }

    /// True when the update banner or an open changelog needs a redraw.
    fn poll_update_check(&mut self) -> bool {
        let was_pending = self.update_rx.is_some();
        let (update_info, update_rx, received) =
            poll_update_receiver(self.update_rx.take(), self.update_info.take());
        self.update_info = update_info;
        self.update_rx = update_rx;

        let mut changelog_changed = false;
        if was_pending && self.update_rx.is_none() {
            if let Some(dialog) = self.home.changelog_dialog.as_mut() {
                dialog.refresh();
                changelog_changed = true;
            }
        }
        if !received {
            return changelog_changed;
        }

        let Some(info) = self.update_info.as_ref() else {
            return changelog_changed;
        };

        if self.last_installed_version_in_session.as_deref() == Some(info.latest_version.as_str()) {
            tracing::info!(
                target: "update.dedup",
                version = %info.latest_version,
                "skipping: already installed this version this session, restart aoe to use it"
            );
            self.update_info = None;
            return changelog_changed;
        }

        // Auto mode installs in the background; the new binary runs on next launch.
        if crate::session::get_update_settings()
            .update_check_mode
            .auto_installs()
        {
            self.maybe_kick_off_auto_install(info.latest_version.clone());
            self.update_info = None;
            return changelog_changed;
        }

        if self.dismissed_update_version.as_deref() == Some(info.latest_version.as_str()) {
            self.update_info = None;
            return changelog_changed;
        }

        true
    }

    /// Ctrl+X on the update bar: returns whether a line was drawn. It dismisses that line if
    /// it is still current; a live line, or one whose state has since changed, spends the key.
    /// Expired statuses are cleared only by draw: until then they are the line on screen.
    fn dismiss_update_bar(&mut self) -> bool {
        let Some(drawn) = &self.drawn_bar else {
            return false;
        };
        match drawn {
            DrawnBar::Live | DrawnBar::CancelPrompt => {}
            DrawnBar::Pull(drawn) => {
                self.pull.dismiss(drawn);
            }
            DrawnBar::Status(text) => {
                if self.update_status.as_ref().is_some_and(|s| &s.text == text) {
                    self.uncover_status();
                }
            }
            DrawnBar::AppUpdate { version } => {
                if self
                    .update_info
                    .as_ref()
                    .is_some_and(|info| &info.latest_version == version)
                {
                    self.dismissed_update_version = Some(version.clone());
                    persist_dismissed_update_version(Some(version.clone()));
                    self.update_info = None;
                }
            }
            DrawnBar::ImageUpdate { digest } => {
                if self
                    .image_update
                    .as_ref()
                    .is_some_and(|update| &update.remote_digest == digest)
                {
                    self.dismissed_image_digest = Some(digest.clone());
                    self.dismiss_rx = Some((self.dismiss_runner)(digest.clone()));
                    self.image_update = None;
                }
            }
        }
        true
    }

    /// The Update key on a drawn sandbox image line: opens the pull prompt if that update is
    /// still current and no pull is on the bar, and otherwise spends the key. On a drawn failed
    /// or cancelled pull it pulls again if that is still the line, and spends the key if not.
    /// Any other drawn line returns false, leaving the key to the home Update action.
    fn pull_from_update_bar(&mut self) -> bool {
        match &self.drawn_bar {
            Some(DrawnBar::Pull(drawn)) => match self.pull.retry(drawn) {
                None => return false,
                Some(true) => self.start_pull(self.pull_image.clone()),
                Some(false) => {}
            },
            Some(DrawnBar::ImageUpdate { digest }) => {
                if let Some(update) = self
                    .image_update
                    .as_ref()
                    .filter(|update| &update.remote_digest == digest && !self.pull.holds_line())
                {
                    let image = update.image.clone();
                    self.home.prompt_pull_sandbox_image(image);
                }
            }
            _ => return false,
        }
        true
    }

    /// Runs every banner poll. A pull's progress changes each second, so it takes the diffed
    /// repaint: a full clear would flash the screen.
    fn poll_banners(&mut self) -> BannerRedraw {
        BannerRedraw {
            clear: self.poll_update_check() | self.poll_update_status() | self.poll_image_dismiss(),
            repaint: self.poll_pull(),
        }
    }

    fn start_pull(&mut self, image: String) {
        self.pull.start();
        self.pull_image = image.clone();
        self.cancel_after_start = false;
        self.request_pull(PullRequest::Start, image);
    }

    /// A poll waits for the request in flight, and so does a cancel behind a start, which the
    /// Daemon may not have registered yet; otherwise a request replaces the one in flight.
    fn request_pull(&mut self, request: PullRequest, image: String) {
        match (&self.pull_rx, request) {
            (Some(_), PullRequest::Poll) => return,
            (Some((PullRequest::Start, _)), PullRequest::Cancel) => {
                self.cancel_after_start = true;
                return;
            }
            _ => {}
        }
        let flight = (request == PullRequest::Cancel)
            .then(|| self.pull.cancel_flight())
            .flatten();
        // Image-only, it could stop another client's pull that replaced the one shown.
        if request == PullRequest::Cancel && flight.is_none() {
            self.set_pull_status(CANCEL_NO_ID);
            return;
        }
        self.pull_rx = Some((request, (self.pull_runner)(request, image, flight)));
    }

    /// Reads the Daemon's pull state and offer on an interval while a sandbox is in use or a pull
    /// holds the line, whatever this TUI's update checks are: the Daemon decides the offer.
    fn schedule_pull_poll(&mut self, now: std::time::Instant) {
        if now < self.next_pull_poll {
            return;
        }
        self.next_pull_poll = now + image_pull::poll_interval(self.pull.running());
        if self.pull.holds_line() || self.sandbox_in_use() {
            self.request_pull(PullRequest::Poll, self.pull_image.clone());
        }
    }

    /// Whether the sandbox image matters here: the dashboard's banner shows only then too.
    fn sandbox_in_use(&self) -> bool {
        self.home.sandbox_by_default || self.home.instances().any(|i| i.is_sandboxed())
    }

    /// A dismissal the Daemon didn't save still hides the update, until aoe restarts.
    fn poll_image_dismiss(&mut self) -> bool {
        let Some(mut rx) = self.dismiss_rx.take() else {
            return false;
        };
        let saved = match rx.try_recv() {
            Ok(saved) => saved,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                self.dismiss_rx = Some(rx);
                return false;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => false,
        };
        if saved {
            return false;
        }
        self.set_pull_status(DISMISS_UNSAVED);
        true
    }

    fn poll_pull(&mut self) -> bool {
        let Some((request, mut rx)) = self.pull_rx.take() else {
            return false;
        };
        let PullAnswer {
            report,
            offer,
            image,
            flight,
            outcome_flight,
            pull_command,
        } = match rx.try_recv() {
            Ok(answer) => answer,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                self.pull_rx = Some((request, rx));
                return false;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                PullReport::Unavailable.into()
            }
        };
        if let (Some(polled), Some(command)) = (&image, pull_command) {
            self.pull_command = Some((polled.clone(), command));
        }
        let report = match report {
            PullReport::Gated { command: None } => PullReport::Gated {
                command: self
                    .pull_command
                    .as_ref()
                    .filter(|(polled, _)| self.pull_image.is_empty() || *polled == self.pull_image)
                    .map(|(_, command)| command.clone()),
            },
            report => report,
        };
        let applied = self.pull.apply_answer(request, report, outcome_flight);
        // A new id is another pull: a cancel prompt for the one shown ends, and repaints.
        let replaced = self.pull.note_flight(flight);
        // A Start the Daemon didn't answer may never have reached it, so a running pull it then
        // polls may be another client's, which a cancel would stop.
        let start_unanswered = request == PullRequest::Start && applied == Applied::Recheck;
        let changed = match applied {
            Applied::Unchanged => false,
            Applied::Changed => true,
            // The Daemon's Done is the only source of what the pull installed.
            Applied::Updated(digest) => {
                let installed = digest.map(|remote_digest| ImageUpdate {
                    image: self.pull_image.clone(),
                    remote_digest,
                });
                if self.image_update == installed {
                    self.image_update = None;
                }
                self.pulled_image = installed;
                true
            }
            Applied::Unanswered(text) => {
                self.set_pull_status(text);
                true
            }
            // Repainted: the line loses its cancel prompt, and an unsent cancel says so.
            Applied::Recheck => {
                self.next_pull_poll = std::time::Instant::now();
                true
            }
        };
        let offered = offer.is_some_and(|offer| self.offer_image_update(offer));
        // A pull seen running elsewhere is of the image this poll reported on.
        if self.pull.running() && self.pull_image.is_empty() {
            self.pull_image = image.unwrap_or_default();
        }
        if !self.pull.running() && !self.pull.holds_line() {
            self.pull_image.clear();
        }
        if request == PullRequest::Start
            && std::mem::take(&mut self.cancel_after_start)
            && self.pull.running()
        {
            if start_unanswered {
                self.set_pull_status(CANCEL_UNSENT);
            } else {
                self.request_pull(PullRequest::Cancel, self.pull_image.clone());
            }
        }
        offered || changed || replaced
    }

    /// A Daemon's offer replaces the update on the bar, so one dismissed or pulled from the web
    /// leaves it too. The Daemon drops its cached status only after a pull's waiter ends, so a
    /// poll just after Done can still offer the update that pull installed.
    fn offer_image_update(&mut self, offer: ImageOffer) -> bool {
        let update = match offer {
            ImageOffer::Update(update)
                if self.dismissed_image_digest.as_ref() != Some(&update.remote_digest)
                    && self.pulled_image.as_ref() != Some(&update) =>
            {
                Some(update)
            }
            _ => None,
        };
        if self.image_update == update {
            return false;
        }
        self.image_update = update;
        true
    }

    /// Only a writable tarball install can update unattended: Homebrew wants
    /// `brew upgrade` and sudo can't prompt without a TTY.
    fn maybe_kick_off_auto_install(&mut self, version: String) {
        use crate::update::install::{detect_install_method, perform_update, InstallMethod};

        if self.update_status_rx.is_some() {
            tracing::info!(
                target: "update.auto",
                "auto mode skipped: update already in progress"
            );
            return;
        }

        let method = match detect_install_method() {
            Ok(m) => m,
            Err(e) => {
                tracing::info!(
                    target: "update.auto",
                    error = %e,
                    "auto mode skipped: install method detection failed"
                );
                return;
            }
        };
        let writable = match &method {
            InstallMethod::Tarball { binary_path } => {
                crate::update::install::parent_is_writable(binary_path)
            }
            _ => false,
        };
        if !writable {
            tracing::info!(
                target: "update.auto",
                ?method,
                "auto mode skipped: install method needs an interactive update"
            );
            return;
        }

        self.set_status(format!("auto-updating to v{version} in background…"));
        self.pending_install_version = Some(version.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.update_status_rx = Some(rx);
        let handle = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let result = handle.block_on(perform_update(&method, &version, None));
            _ = tx.send(result);
        });
    }

    fn poll_update_status(&mut self) -> bool {
        let Some(mut rx) = self.update_status_rx.take() else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(())) => {
                self.last_installed_version_in_session = self.pending_install_version.take();
                self.update_status = Some(UpdateStatus::persistent(
                    "update complete. Restart aoe to use the new version.".into(),
                ));
                true
            }
            Ok(Err(e)) => {
                self.pending_install_version = None;
                self.set_status(format!("update failed: {e}"));
                true
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                self.update_status_rx = Some(rx);
                false
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.pending_install_version = None;
                self.set_status("update task ended unexpectedly");
                true
            }
        }
    }

    /// Homebrew and sudo installs suspend the TUI so prompts can use the terminal.
    fn spawn_update(
        &mut self,
        method: crate::update::install::InstallMethod,
        version: String,
    ) -> Result<()> {
        use crate::update::install::InstallMethod;

        let needs_sudo = matches!(
            &method,
            InstallMethod::Tarball { binary_path }
                if !crate::update::install::parent_is_writable(binary_path)
        );

        if matches!(method, InstallMethod::Homebrew { .. }) || needs_sudo {
            let Some(suspension) = self.admit_terminal_handoff()? else {
                return Ok(());
            };
            self.set_status(format!("updating to v{version}…"));
            let method_clone = method.clone();
            let version_clone = version.clone();
            let result = self.with_raw_mode_disabled(suspension, move || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        crate::update::install::perform_update(&method_clone, &version_clone, None)
                            .await
                    })
                })
            })?;
            match result {
                Ok(()) => {
                    self.last_installed_version_in_session = Some(version.clone());
                    self.update_status = Some(UpdateStatus::persistent(
                        "update complete. Restart aoe to use the new version.".into(),
                    ));
                }
                Err(e) => {
                    self.set_status(format!("update failed: {e}"));
                }
            }
        } else {
            // `perform_update`'s future is !Send, so it runs on a thread
            // blocking on the existing runtime.
            self.set_status(format!("updating to v{version}…"));
            self.pending_install_version = Some(version.clone());
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.update_status_rx = Some(rx);
            let handle = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                let result = handle.block_on(crate::update::install::perform_update(
                    &method, &version, None,
                ));
                _ = tx.send(result);
            });
        }
        Ok(())
    }
}

fn persist_dismissed_update_version(version: Option<String>) {
    let result = update_app_state(|state| {
        state.dismissed_update_version = version;
    });
    if let Err(e) = result {
        tracing::warn!(
            target: "update.snooze",
            error = %e,
            "failed to persist dismissed_update_version"
        );
    }
}

/// `elapsed = None` means no check ran yet, so enabling checks fires immediately.
fn should_spawn_periodic_update_check(
    elapsed: Option<Duration>,
    interval: Duration,
    rx_in_flight: bool,
    mode_enabled: bool,
) -> bool {
    if rx_in_flight || !mode_enabled {
        return false;
    }
    match elapsed {
        None => true,
        Some(e) => e >= interval,
    }
}

/// Returns (update_info, update_rx, was_update_received).
fn poll_update_receiver(
    rx: Option<tokio::sync::oneshot::Receiver<anyhow::Result<UpdateInfo>>>,
    current_info: Option<UpdateInfo>,
) -> (
    Option<UpdateInfo>,
    Option<tokio::sync::oneshot::Receiver<anyhow::Result<UpdateInfo>>>,
    bool,
) {
    if let Some(mut rx) = rx {
        match rx.try_recv() {
            Ok(result) => {
                if let Ok(info) = result {
                    if info.available {
                        return (Some(info), None, true);
                    }
                }
                (current_info, None, false)
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                (current_info, Some(rx), false)
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => (current_info, None, false),
        }
    } else {
        (current_info, None, false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskRefreshDecision {
    FullHeartbeat,
    StorageOnly,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskRefreshPlan {
    decision: DiskRefreshDecision,
    full_heartbeat_deferred: bool,
}

fn take_config_refresh_kick(live_idle: bool, config_dirty: &std::sync::atomic::AtomicBool) -> bool {
    live_idle && config_dirty.swap(false, std::sync::atomic::Ordering::Acquire)
}

/// Storage-only refreshes stay eligible during live-send; full reloads need idle.
fn decide_disk_refresh(live_idle: bool, heartbeat_due: bool, dirty: bool) -> DiskRefreshDecision {
    if live_idle && heartbeat_due {
        DiskRefreshDecision::FullHeartbeat
    } else if heartbeat_due || dirty {
        DiskRefreshDecision::StorageOnly
    } else {
        DiskRefreshDecision::None
    }
}

/// Keep an overdue full heartbeat across storage-only resets so it runs once live-send exits.
fn plan_disk_refresh(
    live_idle: bool,
    heartbeat_due: bool,
    dirty: bool,
    full_heartbeat_deferred: bool,
) -> DiskRefreshPlan {
    let decision = decide_disk_refresh(
        live_idle,
        heartbeat_due || (live_idle && full_heartbeat_deferred),
        dirty,
    );
    let full_heartbeat_deferred = match decision {
        DiskRefreshDecision::FullHeartbeat => false,
        DiskRefreshDecision::StorageOnly if !live_idle && heartbeat_due => true,
        _ => full_heartbeat_deferred,
    };
    DiskRefreshPlan {
        decision,
        full_heartbeat_deferred,
    }
}

/// Log and record config reload errors, keeping a malformed config from resetting
/// safety settings like `confirm_before_quit` to defaults.
fn handle_tick_reload_config(
    result: anyhow::Result<()>,
    state: &mut crate::tui::home::ReloadFailureState,
) {
    if let Err(ref e) = result {
        tracing::warn!(
            target: "tui.file_watch",
            error = %e,
            "tick config reload failed; preserving in-memory config, will retry on next tick"
        );
    }
    if state.record_config(&result) {
        tracing::info!(
            target: "tui.file_watch",
            "config reload recovered"
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum QuitIntent {
    /// Ctrl+Q is reserved for leaving live-send and never quits.
    Ignore,
    ConfirmDuringCreation,
    Confirm,
    Quit,
}

struct DaemonRestart {
    result: tokio::sync::oneshot::Receiver<Result<(), String>>,
    stage: tokio::sync::watch::Receiver<String>,
}

fn restart_stage_line(event: crate::migrations::progress::Event) -> Option<String> {
    use crate::migrations::progress::Event;
    match event {
        Event::Started {
            name,
            position,
            total,
            ..
        } => Some(format!("Migrating data ({position}/{total}): {name}")),
        Event::Step(line) | Event::Progress(line) => Some(line),
        Event::Notice(_) | Event::SandboxDeferred { .. } | Event::Finished { .. } => None,
    }
}

fn quit_intent(
    modifiers: KeyModifiers,
    creation_pending: bool,
    confirm_before_quit: bool,
) -> QuitIntent {
    if modifiers.contains(KeyModifiers::CONTROL) {
        return QuitIntent::Ignore;
    }
    if creation_pending {
        return QuitIntent::ConfirmDuringCreation;
    }
    if confirm_before_quit {
        return QuitIntent::Confirm;
    }
    QuitIntent::Quit
}

/// Writes `ready` or `busy` to `AOE_E2E_RUNTIME_STATE` when it changes, so e2e tests can wait
/// for an applied receipt without a footer label.
#[cfg(debug_assertions)]
fn e2e_report_runtime(settled: bool) {
    use std::sync::atomic::{AtomicU8, Ordering};
    static LAST: AtomicU8 = AtomicU8::new(u8::MAX);
    let Some(path) = std::env::var_os("AOE_E2E_RUNTIME_STATE") else {
        return;
    };
    // Recorded only once written, so a failed write is retried on the next draw.
    if LAST.load(Ordering::SeqCst) != u8::from(settled)
        && std::fs::write(path, if settled { "ready" } else { "busy" }).is_ok()
    {
        LAST.store(u8::from(settled), Ordering::SeqCst);
    }
}

#[cfg(debug_assertions)]
pub(crate) fn e2e_render_ack(initial: bool) -> Result<()> {
    let Some(path) = std::env::var_os("AOE_E2E_INPUT_BARRIER") else {
        return Ok(());
    };
    let sequence = if initial {
        0
    } else {
        std::fs::read_to_string(&path)?.parse::<u64>()? + 1
    };
    std::fs::write(path, sequence.to_string())?;
    super::terminal_output::acknowledge(sequence);
    Ok(())
}

impl App {
    #[cfg(debug_assertions)]
    fn acknowledge_e2e_input(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<()> {
        // Clear stale readiness before the harness can observe the render marker.
        if !self.home.runtime_settled() {
            e2e_report_runtime(false);
        }
        e2e_render_ack(false)?;
        self.draw(terminal)
    }

    async fn handle_key(
        &mut self,
        key: KeyEvent,
        terminal: &mut Terminal<TuiBackend>,
    ) -> Result<()> {
        #[cfg(debug_assertions)]
        if key.code == KeyCode::F(12) && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
            return self.acknowledge_e2e_input(terminal);
        }
        // Some keys never reach Home, which ends it too.
        self.home.end_hover_preview();
        // Taken before any key is routed, so every key ends the cancel prompt; only the
        // confirming key, reaching the pull below, can still act on it.
        let cancel_armed = self.pull.take_cancel_arm();
        // A key routed away below still acknowledges the Done line that was on screen.
        let drawn_pull = match &self.drawn_bar {
            Some(DrawnBar::Pull(drawn)) => Some(drawn.clone()),
            _ => None,
        };
        let done_drawn = drawn_pull.as_ref();
        if self.home.hold_key(key) {
            self.pull.other_key(done_drawn);
            return Ok(());
        }
        let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL;
        if !ctrl_c
            && (self.home.retained_reader_focused() || self.home.suggestions_pane_focused())
            && !self.home.has_non_live_send_overlay()
        {
            self.pull.other_key(done_drawn);
            let _ = self.home.handle_key(key, self.update_info.as_ref());
            return Ok(());
        }
        // Hold input for a connecting mount or one still waiting for Fresh.
        if !ctrl_c && !self.home.has_dialog() && self.hold_key_for_pending_structured_view(&key) {
            self.pull.other_key(done_drawn);
            return Ok(());
        }
        // An ACTIVE embedded view owns the keyboard; a mere preview does not.
        if self
            .home
            .structured_preview
            .as_ref()
            .is_some_and(|v| v.is_active())
        {
            self.pull.other_key(done_drawn);
            self.route_structured_event(Event::Key(key)).await;
            return Ok(());
        }
        let cancels_pull = bindings::is_bound(
            bindings::ActionId::CancelImagePull,
            self.home.strict_hotkeys,
            &key,
        ) && !self.home.has_dialog()
            && self.pull.running();
        // Ctrl+E only asks; `y` within the prompt's time cancels.
        if cancels_pull {
            if let Err(refusal) = self.pull.arm_cancel(std::time::Instant::now()) {
                self.set_pull_status(refusal);
            }
            return Ok(());
        }
        let confirming = key.code == CONFIRM_CANCEL_PULL
            && key.modifiers == KeyModifiers::NONE
            && !self.home.has_dialog();
        if confirming
            && self
                .pull
                .confirms_cancel(cancel_armed, std::time::Instant::now())
        {
            self.request_pull(PullRequest::Cancel, self.pull_image.clone());
            return Ok(());
        }
        // The key answers the prompt on screen even once its time is up: it cancels nothing,
        // and Home doesn't read it as its own `y`.
        if confirming && self.drawn_bar == Some(DrawnBar::CancelPrompt) {
            return Ok(());
        }
        self.pull.other_key(done_drawn);
        let dismisses_bar = bindings::is_bound(
            bindings::ActionId::DismissUpdateBanner,
            self.home.strict_hotkeys,
            &key,
        ) && !self.home.has_dialog();
        match (key.code, key.modifiers) {
            // Ctrl+C belongs to the agent in live-send.
            (KeyCode::Char('c'), KeyModifiers::CONTROL) if !self.home.is_live_send_capturing() => {
                if self.home.is_creating_stub_selected() {
                    self.home.cancel_creation();
                    return Ok(());
                }
                if self.home.is_creation_pending() && !self.home.has_dialog() {
                    self.home.show_quit_during_creation_confirm();
                    return Ok(());
                }
                self.should_quit = true;
                return Ok(());
            }
            // `quit_intent` owns the modifier rules (Ctrl+q is swallowed for live-send), so
            // the Quit chord is probed bare.
            (code, modifiers)
                if !self.home.has_dialog()
                    && bindings::is_bound(
                        bindings::ActionId::Quit,
                        self.home.strict_hotkeys,
                        &KeyEvent::new(code, KeyModifiers::NONE),
                    ) =>
            {
                match quit_intent(
                    modifiers,
                    self.home.is_creation_pending(),
                    self.home.confirm_before_quit(),
                ) {
                    QuitIntent::Ignore => {}
                    QuitIntent::ConfirmDuringCreation => {
                        self.home.show_quit_during_creation_confirm();
                    }
                    QuitIntent::Confirm => {
                        self.home.show_quit_confirm();
                    }
                    QuitIntent::Quit => {
                        self.should_quit = true;
                    }
                }
                return Ok(());
            }
            // No `needs_redraw`: its full clear flashes the screen.
            // Clipboard output can finish a pending frame before draw collects its receipt.
            _ if dismisses_bar
                && (self.pending_presentation.is_some() || self.dismiss_update_bar()) =>
            {
                return Ok(());
            }
            _ if bindings::is_bound(bindings::ActionId::Update, self.home.strict_hotkeys, &key)
                && !self.home.has_dialog()
                && (self.pending_presentation.is_some() || self.pull_from_update_bar()) =>
            {
                return Ok(());
            }
            _ => {}
        }
        if let Some(action) = self.home.handle_key(key, self.update_info.as_ref()) {
            self.execute_action(action, terminal)?;
        }

        // Drained after the key: `execute_action` may have just stashed them.
        if let Some(session_id) = self.pending_view_switch.take() {
            self.perform_view_switch(&session_id, terminal).await?;
        }

        self.drain_pending_session_actions().await?;

        if let Some(session_id) = self.pending_smart_rename.take() {
            self.perform_smart_rename(&session_id);
        }

        Ok(())
    }

    fn perform_smart_rename(&mut self, session_id: &str) {
        let title = self
            .home
            .get_instance(session_id)
            .map(|row| row.title.clone())
            .unwrap_or_default();
        match self.home.session_feed.submit_request(
            session_id.to_owned(),
            crate::tui::session_feed::SessionRequest::SmartRename,
        ) {
            Ok(()) => self.set_status(format!("auto-naming \"{title}\"…")),
            Err(error) => self.set_status(format!("auto-name failed: {error}")),
        }
    }

    /// Switch views against the located runtime without changing daemon exposure.
    async fn perform_view_switch(
        &mut self,
        session_id: &str,
        terminal: &mut Terminal<TuiBackend>,
    ) -> Result<()> {
        use crate::acp::client::{locate_daemon, HttpClient};

        let Some(inst) = self.home.get_instance(session_id) else {
            return Ok(());
        };
        let to_structured = !inst.is_structured();
        let title = inst.title.clone();

        self.set_status("Connecting to the daemon…");
        self.draw(terminal)?;
        let endpoint = match locate_daemon().await {
            Ok(endpoint) => endpoint,
            Err(e) => {
                // The failure hint is multi-line; a status is one row.
                let first = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("unknown error")
                    .to_string();
                self.set_status(format!("view switch failed: {first}"));
                return Ok(());
            }
        };
        let http = match HttpClient::new(endpoint) {
            Ok(h) => h,
            Err(e) => {
                self.set_status(format!("view switch failed: {e}"));
                return Ok(());
            }
        };
        let result = if to_structured {
            http.acp_enable(session_id).await
        } else {
            http.acp_disable(session_id).await
        };
        self.set_status(match result {
            Ok(()) if to_structured => format!("\"{title}\" switched to the structured view"),
            Ok(()) => format!("\"{title}\" switched to the terminal view"),
            Err(e) => format!("view switch failed: {e}"),
        });
        Ok(())
    }

    async fn submit_operation_retry(&mut self, intent: OperationRetryIntent) {
        use crate::acp::client::{locate_daemon, HttpClient, HttpError};

        let id = &intent.session_id;
        let Some(instance) = self.home.get_instance(id) else {
            let error = HttpError::SessionNotFound(id.clone());
            self.report_operation_retry_error(intent, error);
            return;
        };
        let structured = instance.is_structured();
        if self.home.operation_retry_expected(id) != Some(intent.expected.as_str()) {
            self.report_operation_retry_error(intent, HttpError::RecoveryRetryRefused);
            return;
        }

        let client: Result<HttpClient> =
            async { Ok(HttpClient::new(locate_daemon().await?)?) }.await;
        let client = match client {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(?error, "Could not connect for operation Retry");
                self.home.keep_operation_retry_draft(
                    intent.session_id,
                    intent.text,
                    "Could not connect to the runtime.",
                );
                return;
            }
        };
        let result = if structured {
            client
                .prompt_with_recovery(
                    id,
                    &intent.text,
                    None,
                    true,
                    crate::daemon::PromptOrigin::Tui,
                    Some(&intent.expected),
                )
                .await
                .map(|_| ())
        } else {
            client
                .send_terminal_existing(id, &intent.text, &intent.expected)
                .await
        };
        match result {
            Ok(()) => self.set_status("Explicit input submitted without revival"),
            Err(error) => self.report_operation_retry_error(intent, error),
        }
    }

    fn report_operation_retry_error(
        &mut self,
        intent: OperationRetryIntent,
        error: crate::acp::client::HttpError,
    ) {
        use crate::acp::client::HttpError;
        use crate::tui::dialogs::{InfoDialog, ScrollMode};

        tracing::warn!(?error, "Operation Retry failed");
        let (title, message) = match error {
            HttpError::RecoveryRetryRefused => {
                self.home.keep_operation_retry_draft(
                    intent.session_id,
                    intent.text,
                    "The current recovery no longer allows Retry.",
                );
                return;
            }
            HttpError::Server { ref body, .. } if body == "input_line_unreadable" => {
                self.home.keep_operation_retry_draft(
                    intent.session_id,
                    intent.text,
                    crate::tmux::InputLine::UNREADABLE_MESSAGE,
                );
                return;
            }
            HttpError::SessionNotFound(_) => (
                "Session Unavailable",
                "This session is no longer available. Input (read-only copy):",
            ),
            _ => (
                "Operation Retry Not Confirmed",
                "Delivery could not be confirmed. Inspect the session before sending more input.\n\nInput with unconfirmed delivery (read-only copy):",
            ),
        };
        self.home.info_dialog = Some(
            InfoDialog::sized_to_fit(title, &format!("{message}\n\n{}", intent.text))
                .with_scroll_mode(ScrollMode::Top),
        );
    }

    async fn drain_pending_session_actions(&mut self) -> Result<()> {
        if let Some(intent) = self.pending_operation_retry.take() {
            self.submit_operation_retry(intent).await;
        }
        if let Some(id) = self.pending_structured_view_open.take() {
            self.open_structured_view(&id).await?;
        }
        Ok(())
    }

    /// Enter the structured view against the located runtime.
    async fn open_structured_view(&mut self, session_id: &str) -> Result<()> {
        use crate::acp::client::locate_daemon;

        // Archived rows render a placeholder; an active view would capture keys invisibly.
        if self
            .home
            .get_instance(session_id)
            .is_some_and(|inst| inst.is_archived() || inst.is_trashed())
        {
            self.set_status(
                "This session is archived; restore it first to open the structured view",
            );
            return Ok(());
        }
        if self
            .home
            .structured_preview
            .as_ref()
            .is_some_and(|v| v.session_id() == session_id)
        {
            self.activate_embedded();
            self.drain_pending_paste_for_structured_view(session_id)
                .await;
            return Ok(());
        }
        // A mount for this row is already connecting off the loop: a second
        // connect here would block the loop and replay what it is about to
        // install, so it hands the screen over when it lands.
        if self
            .structured_mount
            .as_ref()
            .is_some_and(|(target, _)| target == session_id)
        {
            self.home.structured_mount_activate = Some(session_id.to_owned());
            return Ok(());
        }
        match locate_daemon().await {
            Ok(endpoint) => {
                self.connect_embedded_structured(endpoint, session_id).await;
                self.activate_embedded();
                self.drain_pending_paste_for_structured_view(session_id)
                    .await;
            }
            Err(e) => {
                let first = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("unknown error")
                    .to_string();
                self.set_status(format!("structured view: {first}"));
            }
        }
        Ok(())
    }

    /// Live-send is exited first: both own the preview pane and keyboard.
    fn activate_embedded(&mut self) {
        self.home.exit_live_send_if_active();
        if let Some(v) = self.home.structured_preview.as_mut() {
            v.activate();
        }
    }

    async fn route_structured_event(&mut self, event: Event) {
        let Some(view) = &mut self.home.structured_preview else {
            return;
        };
        match view.handle_event(event).await {
            Ok(true) => view.deactivate(),
            Ok(false) => {}
            Err(error) => {
                self.close_embedded_structured();
                self.set_status(format!("structured view: {error}"));
            }
        }
    }

    async fn route_paste_burst(
        &mut self,
        text: &str,
        trailing_enter: Option<KeyEvent>,
        terminal: &mut Terminal<TuiBackend>,
    ) -> Result<()> {
        let embedded = !text.is_empty()
            && self
                .home
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active());
        let previously_presented = self.home.presentation_ready;
        if !text.is_empty() {
            self.route_pasted_text(text).await;
        }
        if embedded {
            if let Some(enter) = trailing_enter.filter(|_| previously_presented) {
                if let Some(revision) = self
                    .home
                    .structured_preview
                    .as_mut()
                    .and_then(|view| view.burst_composer_revision())
                {
                    self.pending_burst_enter = Some((revision, enter));
                    self.draw(terminal)?;
                    self.finish_burst_enter(terminal).await?;
                }
            }
            return Ok(());
        }
        if let Some(enter) = trailing_enter.filter(|_| !self.should_quit) {
            self.handle_key(enter, terminal).await?;
        }
        Ok(())
    }

    fn cancel_burst_enter_on_input(&mut self, event: &Event) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => {}
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => {}
            _ => self.pending_burst_enter = None,
        }
    }

    async fn finish_burst_enter(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<()> {
        let Some((revision, enter)) = self.pending_burst_enter else {
            return Ok(());
        };
        let feed_changed = self.home.apply_session_feed_before_input();
        self.needs_redraw |= feed_changed;
        let selected = self.home.selected_structured_session();
        let same_target = self.home.structured_preview.as_mut().is_some_and(|view| {
            selected.as_deref() == Some(view.session_id())
                && view.burst_composer_revision() == Some(revision)
        });
        if self.should_quit
            || !same_target
            || self.home.has_non_live_send_overlay()
            || self.home.retained_reader_focused()
            || self.home.suggestions_pane_focused()
        {
            self.pending_burst_enter = None;
        } else if self.home.presentation_ready
            && !feed_changed
            && self
                .home
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.interaction_presented())
        {
            self.pending_burst_enter = None;
            self.handle_key(enter, terminal).await?;
        }
        Ok(())
    }

    /// Where pasted text goes: the row Enter is waiting for, else the active
    /// view, else Home. Every paste path (bracketed paste and a Mosh-stripped
    /// burst replayed as keys) routes through here.
    async fn route_pasted_text(&mut self, text: &str) {
        if let Some(target) = self.pending_structured_owner() {
            self.home
                .pending_paste_for_structured_view
                .entry(target)
                .or_default()
                .push_str(text);
            return;
        }
        if let Some(view) = self
            .home
            .structured_preview
            .as_mut()
            .filter(|v| v.is_active())
        {
            if let Err(e) = view.handle_event(Event::Paste(text.to_owned())).await {
                self.close_embedded_structured();
                self.update_status = Some(UpdateStatus::transient(format!("structured view: {e}")));
            }
            return;
        }
        if !self.home.hold_paste(text) {
            self.home.handle_paste(text);
        }
    }

    /// Whether a cell belongs to the mounted structured view. In Terminal and Tool view it is
    /// behind the pane on screen.
    fn over_structured_view(&self, col: u16, row: u16) -> bool {
        let cell = ratatui::layout::Position::from((col, row));
        self.home.structured_preview.is_some()
            && self.home.view_mode == crate::tui::home::ViewMode::Structured
            && self.home.preview_pane_area.contains(cell)
    }

    /// Finish a click on a pane.
    fn focus_pressed_pane(&mut self, col: u16, row: u16) -> bool {
        let focused = self.home.focus_pressed_pane(col, row);
        if focused {
            self.release_structured_input();
        }
        focused
    }

    /// A terminal pane takes the input from the row's structured view, active or still
    /// connecting. A draft stays with the view; a prompt already submitted goes out when the
    /// view is opened again.
    fn release_structured_input(&mut self) {
        self.home.structured_mount_activate = None;
        self.home.structured_paste_drain = None;
        if let Some(view) = self.home.structured_preview.as_mut() {
            view.deactivate();
        }
    }

    /// Type what was held for the pane a click just focused. A key that leaves live mode
    /// drops the rest, which Home would run as shortcuts.
    async fn deliver_held_input(&mut self, terminal: &mut Terminal<TuiBackend>) -> Result<()> {
        use crate::tui::home::pane_focus::HeldInput;
        for input in self.home.take_held_input() {
            if self.home.live_send.is_none() {
                break;
            }
            match input {
                HeldInput::Key(key) => self.handle_key(key, terminal).await?,
                HeldInput::Paste(text) => self.route_pasted_text(&text).await,
            }
        }
        Ok(())
    }

    /// The row Enter is still connecting or waiting for Fresh, while it is
    /// still selected. A click may move selection before reconciliation.
    fn pending_structured_owner(&mut self) -> Option<String> {
        let target = self
            .home
            .pending_structured_input_owner()
            .map(str::to_owned);
        if self.home.structured_mount_activate != target {
            self.home.structured_mount_activate = None;
        }
        target
    }

    /// Hold keys while the mount is connecting or waiting for Fresh. Returns
    /// true when the key was consumed.
    fn hold_key_for_pending_structured_view(&mut self, key: &KeyEvent) -> bool {
        let Some(target) = self.pending_structured_owner() else {
            return false;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.home
                    .pending_paste_for_structured_view
                    .entry(target)
                    .or_default()
                    .push_str(&c.to_string());
            }
            // Enter is a submit, not text: it freezes what precedes it so no
            // later key can rewrite a segment already on its way.
            (KeyCode::Enter, KeyModifiers::NONE) => {
                self.home
                    .pending_paste_for_structured_view
                    .entry(target)
                    .or_default()
                    .submit();
            }
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                if let Some(pending) = self.home.pending_paste_for_structured_view.get_mut(&target)
                {
                    pending.backspace();
                }
            }
            // Esc gives up the hold instead of being swallowed until the
            // connect settles. The text stays this row's unsent draft: Home's
            // paste buffer belongs to whichever row is selected next.
            (KeyCode::Esc, _) => {
                self.release_structured_input();
                return false;
            }
            _ => {}
        }
        true
    }

    /// Deliver paste buffered for the row whose in-flight mount just took the
    /// screen for Enter; `poll_structured_mount` names that row.
    async fn drain_structured_paste(&mut self) {
        let Some(sid) = self.home.structured_paste_drain.as_deref() else {
            return;
        };
        if self.home.fresh_restart_in_flight.contains_key(sid) {
            return;
        }
        match self.home.structured_preview.as_ref() {
            Some(view) if view.session_id() == sid => {
                if !view.can_submit_prompt_intent()
                    && self
                        .home
                        .pending_paste_for_structured_view
                        .get(sid)
                        .is_some_and(|pending| !pending.has_draft())
                {
                    return;
                }
                if let Some(sid) = self.home.structured_paste_drain.take() {
                    self.drain_pending_paste_for_structured_view(&sid).await;
                }
            }
            _ => self.home.structured_paste_drain = None,
        }
    }

    /// Consume the requested session's pending input only if that session mounted.
    async fn drain_pending_paste_for_structured_view(&mut self, session_id: &str) {
        if self.home.fresh_restart_in_flight.contains_key(session_id) {
            self.home.structured_paste_drain = Some(session_id.to_owned());
            return;
        }
        let Some(view) = self
            .home
            .structured_preview
            .as_mut()
            .filter(|view| view.session_id() == session_id)
        else {
            return;
        };
        let pending_inputs = &mut self.home.pending_paste_for_structured_view;
        if !view.can_submit_prompt_intent() {
            let Some(pending) = pending_inputs.get_mut(session_id) else {
                return;
            };
            let draft = pending.take_draft();
            if pending.has_completed() {
                self.home.structured_paste_drain = Some(session_id.to_owned());
            } else {
                pending_inputs.remove(session_id);
            }
            // Readiness gates replay, not visibility of the unsent draft.
            if !draft.text.is_empty() {
                let mut held = view.take_held_draft();
                held.append(draft, "\n");
                view.paste_draft(held).await;
            }
            return;
        }
        let Some(pending) = pending_inputs.remove(session_id) else {
            return;
        };
        let (mut unsent, mut draft) = pending.into_parts();

        // A restored submit owns its original Enter. The later draft waits for replay.
        if view.last_submit_rejected() {
            if let Some(restored) = view.take_restored_prompt() {
                unsent.insert(0, restored);
            }
        }
        let mut held = view.take_held_draft();
        if !held.text.trim().is_empty() {
            held.append(draft, "\n");
            draft = held;
        }
        while let Some(segment) = unsent.first().cloned() {
            let accepted = view.accepted_submits();
            view.submit_replayed_segment(segment).await;
            if view.accepted_submits() == accepted {
                let restored = view.take_unsubmitted_draft();
                if restored.id.is_some() {
                    unsent[0] = restored;
                }
                break;
            }
            unsent.remove(0);
        }
        let mut remaining = crate::tui::structured_view::PromptDraft::default();
        for segment in unsent {
            remaining.append(segment, "\n");
        }
        remaining.append(draft, "\n");
        if !remaining.text.is_empty() {
            view.paste_draft(remaining).await;
        }
    }

    /// Mount in preview state; the caller activates it when entering.
    async fn connect_embedded_structured(
        &mut self,
        endpoint: crate::daemon::DaemonEndpoint,
        session_id: &str,
    ) {
        use crate::tui::structured_view::embedded::EmbeddedView;

        match EmbeddedView::connect(endpoint, session_id).await {
            Ok(view) => {
                self.home.close_structured_preview();
                self.home.structured_preview = Some(view);
                self.preview_mount_pending = None;
                self.structured_mount_failed = None;
                // Enter mounted this session itself: a connect still queued for it
                // would land on a view the user is already typing into.
                if self
                    .structured_mount
                    .as_ref()
                    .is_some_and(|(target, _)| target == session_id)
                {
                    self.structured_mount = None;
                }
            }
            Err(e) => {
                self.set_status(format!("structured view: {e}"));
            }
        }
    }

    /// Connect a preview mount off the event loop. Selecting a row must never
    /// wait on this: the connect replays every transcript page in turn, which is
    /// long enough that awaiting it here freezes both render and input.
    fn start_structured_mount(
        &mut self,
        endpoint: crate::daemon::DaemonEndpoint,
        session_id: &str,
    ) {
        use crate::tui::structured_view::embedded::EmbeddedView;

        let (mut tx, rx) = tokio::sync::oneshot::channel();
        let mount_session = session_id.to_owned();
        tokio::spawn(async move {
            // A mount the selection left behind replays the whole transcript for
            // nobody unless it is cut short when the receiver goes away.
            let result = tokio::select! {
                result = EmbeddedView::connect(endpoint, &mount_session) => {
                    result.map_err(|e| format!("structured view: {e}"))
                }
                _ = tx.closed() => return,
            };
            _ = tx.send(result);
        });
        self.structured_mount = Some((session_id.to_owned(), rx));
    }

    /// Install a finished preview mount, or drop one the selection left behind.
    /// Returns true when the pane or its loading state changed, which a discarded
    /// mount also does: the placeholder and any error status are only painted by
    /// a redraw.
    fn poll_structured_mount(&mut self) -> bool {
        use tokio::sync::oneshot::error::TryRecvError;

        let Some((target, mut rx)) = self.structured_mount.take() else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => {
                self.structured_mount = Some((target, rx));
                return false;
            }
            Err(TryRecvError::Closed) => Err("structured view: mount was cancelled".to_owned()),
        };
        // Leave another row's debounce and loading flag alone: a stale
        // completion for this row must not restart them.
        let another_row_pending = self
            .preview_mount_pending
            .as_ref()
            .is_some_and(|(pending, _)| *pending != target);
        if !another_row_pending {
            self.clear_preview_mount_pending();
        }
        // A completion is only wanted while the daemon sidebar is still the
        // source: the row can survive going offline, and its mount must not.
        let wanted = self.home.sidebar_source == crate::tui::session_feed::SidebarSource::Daemon
            && self.home.selected_structured_session().as_deref() == Some(target.as_str());
        // The target may have mounted while this connected, whether Enter opened
        // it or it is a view the user has since left. Either way it already holds
        // a draft that a replacement would drop.
        let mounted = self
            .home
            .structured_preview
            .as_ref()
            .is_some_and(|view| view.session_id() == target.as_str());
        let activate = self.home.structured_mount_activate.as_deref() == Some(target.as_str());
        if activate {
            self.home.structured_mount_activate = None;
        }
        match result {
            Ok(view) if wanted && !mounted => {
                self.structured_mount_failed = None;
                self.home.close_structured_preview();
                self.home.structured_preview = Some(view);
                if activate {
                    self.activate_embedded();
                    self.home.structured_paste_drain = Some(target);
                }
                true
            }
            Ok(_) => true,
            Err(e) => {
                if wanted {
                    self.structured_mount_failed = Some(target);
                    self.set_status(e);
                }
                true
            }
        }
    }

    /// No `needs_redraw`: the diffed draw covers the pane, a full clear would flash.
    fn close_embedded_structured(&mut self) {
        self.home.close_structured_preview();
    }

    fn clear_preview_mount_pending(&mut self) {
        self.preview_mount_pending = None;
        self.home.structured_preview_pending = false;
    }

    /// Keep a streaming preview mounted for the selected structured session,
    /// debounced and only while a daemon is already reachable. Only starts the
    /// mount; `poll_structured_mount` installs it once it lands. Returns true if
    /// the mount set changed.
    fn reconcile_structured_preview(&mut self) -> bool {
        self.home.enforce_trash_read_only();
        // A mount whose row the selection has left would replay the whole
        // transcript before `poll_structured_mount` discarded it, so drop the
        // receiver and let the task's `tx.closed()` cut it short.
        let selected = self.home.selected_structured_session();
        if self
            .structured_mount
            .as_ref()
            .is_some_and(|(target, _)| selected.as_deref() != Some(target.as_str()))
        {
            self.structured_mount = None;
            self.home.structured_mount_activate = None;
        }
        // A failure is remembered only for the row it belongs to, so the early
        // returns below cannot strand it on a row the user has come back to.
        let selecting_failed_row = self
            .structured_mount_failed
            .as_deref()
            .is_some_and(|failed| {
                self.home.selected_structured_session().as_deref() == Some(failed)
            });
        if !selecting_failed_row {
            self.structured_mount_failed = None;
        }
        let retained = self
            .home
            .selected_session
            .as_deref()
            .and_then(|id| self.home.get_instance(id))
            .filter(|inst| inst.is_trashed());
        if let Some(inst) = retained {
            let matches = self
                .home
                .retained_preview
                .as_ref()
                .is_some_and(|view| view.matches(inst));
            if !matches {
                let view = crate::tui::structured_view::embedded::RetainedView::new(
                    crate::acp::client::discover().ok(),
                    inst,
                );
                if self.home.retained_preview.is_some() && !self.home.retained_reader_focused() {
                    self.home.retained_scroll_offset = 0;
                    self.home.retained_focus = None;
                }
                self.home.retained_preview = Some(view);
                self.home.clear_preview_selection();
            }
            self.clear_preview_mount_pending();
            self.close_embedded_structured();
            let changed = self
                .home
                .retained_preview
                .as_mut()
                .is_some_and(|view| view.tick());
            if changed {
                self.home.clear_preview_selection();
            }
            return changed || !matches;
        }
        let removed_retained = self.home.retained_preview.take().is_some();
        if removed_retained {
            self.home.retained_focus = None;
            self.home.retained_scroll_offset = 0;
        }
        if self.home.sidebar_source != crate::tui::session_feed::SidebarSource::Daemon {
            self.clear_preview_mount_pending();
            self.structured_mount = None;
            self.home.structured_mount_activate = None;
            self.structured_mount_failed = None;
            return self.home.close_structured_preview();
        }
        if removed_retained {
            self.home.clear_preview_selection();
            self.home.close_structured_preview();
        }
        // An active view stays unless a peer deleted, flipped, or archived its
        // session, or the selection moved: it would capture keys invisibly.
        if let Some(view) = self
            .home
            .structured_preview
            .as_ref()
            .filter(|view| view.is_active())
        {
            let still_valid =
                self.home.selected_structured_session().as_deref() == Some(view.session_id());
            self.clear_preview_mount_pending();
            if !still_valid {
                self.close_embedded_structured();
            }
            return !still_valid;
        }
        let desired = self.home.selected_structured_session();
        let mounted = self
            .home
            .structured_preview
            .as_ref()
            .map(|v| v.session_id());
        if desired.as_deref() == mounted {
            self.clear_preview_mount_pending();
            return false;
        }
        let Some(sid) = desired else {
            self.clear_preview_mount_pending();
            return self.home.close_structured_preview();
        };
        if self.structured_mount_failed.as_deref() == Some(sid.as_str()) {
            // The row already failed to connect: keep the "press Enter" page
            // rather than retrying it on every tick.
            self.clear_preview_mount_pending();
            return false;
        }
        // Cheap discovery only: a down daemon keeps the "press Enter"
        // placeholder, and a stale mount is dropped.
        let Ok(endpoint) = crate::acp::client::discover() else {
            self.clear_preview_mount_pending();
            return self.home.close_structured_preview();
        };
        self.home.structured_preview_pending = true;
        if self
            .structured_mount
            .as_ref()
            .is_some_and(|(target, _)| *target == sid)
        {
            return false;
        }
        const PREVIEW_MOUNT_DEBOUNCE: Duration = Duration::from_millis(120);
        let now = std::time::Instant::now();
        match &self.preview_mount_pending {
            Some((pending, _)) if *pending == sid => {}
            _ => {
                self.preview_mount_pending = Some((sid, now));
                return self.home.close_structured_preview();
            }
        }
        let settled = self
            .preview_mount_pending
            .as_ref()
            .is_some_and(|(_, at)| now.duration_since(*at) >= PREVIEW_MOUNT_DEBOUNCE);
        if !settled {
            return false;
        }
        let sid = self.preview_mount_pending.take().unwrap().0;
        self.start_structured_mount(endpoint, &sid);
        true
    }

    fn start_dashboard_launch(&mut self) {
        let Some(request) = self.home.pending_dashboard_launch.take() else {
            return;
        };
        if self.dashboard_stop_request.is_some() || self.dashboard_stop.is_some() {
            if let Some(serve) = &mut self.home.serve_view {
                serve.begin_stop();
            }
            return;
        }
        if self.dashboard_launch.is_some() {
            return;
        }
        let profile = self
            .home
            .active_profile
            .clone()
            .or_else(|| {
                self.home
                    .session_feed
                    .applied_snapshot()
                    .map(|snapshot| snapshot.contents.default_profile.clone())
            })
            .unwrap_or_default();
        let epoch = self.home.session_feed.applied_epoch().map(str::to_owned);
        self.home.session_feed.suspend_for_dashboard();
        self.home
            .set_sidebar_source(crate::tui::session_feed::SidebarSource::Connecting, None);
        self.home.dashboard_launch = Some(crate::tui::dialogs::DashboardLaunch::Running {
            target: request.target(),
            started_at: std::time::Instant::now(),
        });
        let (result, receiver) = tokio::sync::oneshot::channel();
        self.dashboard_launch = Some(receiver);
        tokio::spawn(async move {
            _ = result.send(request.run(profile, epoch).await);
        });
    }

    fn poll_dashboard_launch(&mut self) -> bool {
        let Some(receiver) = &mut self.dashboard_launch else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return false,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Err(crate::tui::dialogs::ServeLaunchFailure {
                message: "Dashboard startup was interrupted; no reconnect or mutation was replayed. Use aoe serve --status, then reconnect explicitly.".to_owned(),
                log_tail: Default::default(),
                target: None,
            }),
        };
        self.dashboard_launch = None;
        let launch = self.home.dashboard_launch.take();
        if self.dashboard_stop_request.is_some() {
            if let (
                Some(crate::tui::dialogs::DashboardLaunch::Running { started_at, .. }),
                Some(serve),
            ) = (&launch, &mut self.home.serve_view)
            {
                serve.resume_owned_stop(*started_at);
            }
        }
        match result {
            Ok(prepared) if self.dashboard_stop_request.is_some() => {
                self.bind_owned_dashboard_stop(Some(prepared.target), launch);
                drop(prepared.runtime);
            }
            Ok(prepared) => {
                if let Some(serve) = &mut self.home.serve_view {
                    serve.finish_launch(Ok(prepared.target), None);
                }
                self.home.observed_sidebar_view = None;
                self.home.session_feed.connect_prepared(
                    self.home.active_profile.clone().unwrap_or_default(),
                    Some(prepared.runtime),
                );
            }
            Err(failure) if self.dashboard_stop_request.is_some() => {
                self.bind_owned_dashboard_stop(failure.target, launch);
            }
            Err(failure) => {
                let message = failure.message.clone();
                if let Some(serve) = &mut self.home.serve_view {
                    let observed_target = launch.and_then(|launch| launch.observed_target());
                    serve.finish_launch(Err(failure), observed_target);
                } else if let Some(crate::tui::dialogs::DashboardLaunch::Running {
                    target, ..
                }) = launch
                {
                    // Retain the owner's failure until its first presentation.
                    self.home.dashboard_launch =
                        Some(crate::tui::dialogs::DashboardLaunch::Failed { target, failure });
                }
                self.home.set_sidebar_source(
                    crate::tui::session_feed::SidebarSource::Disconnected,
                    Some(&message),
                );
            }
        }
        self.start_dashboard_stop_if_ready();
        true
    }

    /// Keys while the runtime isn't the Daemon and no Web dashboard view is open: the offline
    /// takeover or the "Connecting" screen. Returns true to quit.
    fn handle_runtime_gate_key(&mut self, key: KeyEvent) -> bool {
        use crate::tui::dialogs::DaemonAttention;
        use crate::tui::session_feed::SidebarSource;
        match (key.code, key.modifiers) {
            // Quitting now could leave the old Daemon stopped and no successor started.
            (KeyCode::Char('q'), KeyModifiers::NONE) if self.daemon_restart.is_some() => {}
            (KeyCode::Char('q'), KeyModifiers::NONE)
            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
            (KeyCode::Char('r'), KeyModifiers::NONE)
                if self.home.sidebar_source == SidebarSource::Disconnected =>
            {
                match self.home.offline_attention {
                    DaemonAttention::Outdated(daemon) => self.start_daemon_restart(daemon),
                    DaemonAttention::Restarting => {}
                    _ => self.home.connect_runtime(),
                }
            }
            (KeyCode::Enter, KeyModifiers::NONE)
                if self.home.dashboard_launch.is_some() || self.home.dashboard_stop.is_some() =>
            {
                self.home.open_serve();
            }
            _ => {}
        }
        false
    }

    /// A restart's migrations hold the profile flocks these synchronous reloads
    /// wait on, so the dirty latch and overdue heartbeat are kept for afterwards.
    fn plan_tick_disk_refresh(
        &self,
        live_idle: bool,
        heartbeat_due: bool,
        full_heartbeat_deferred: bool,
    ) -> DiskRefreshPlan {
        if self.daemon_restart.is_some() {
            return DiskRefreshPlan {
                decision: DiskRefreshDecision::None,
                full_heartbeat_deferred,
            };
        }
        let dirty = self
            .home
            .disk_watch
            .dirty
            .swap(false, std::sync::atomic::Ordering::Acquire);
        plan_disk_refresh(live_idle, heartbeat_due, dirty, full_heartbeat_deferred)
    }

    /// Stops the feed first, so the restart's disconnect doesn't replace its takeover.
    fn restart_connected_daemon(&mut self, daemon: crate::daemon::DaemonIncarnation) {
        self.home.session_feed.suspend_for_dashboard();
        self.start_daemon_restart(daemon);
    }

    fn start_daemon_restart(&mut self, daemon: crate::daemon::DaemonIncarnation) {
        let (stage_sender, stage) = tokio::sync::watch::channel("Starting restart".to_owned());
        let (done, result) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let progress: crate::migrations::progress::Reporter =
                std::sync::Arc::new(move |event| {
                    if let Some(line) = restart_stage_line(event) {
                        stage_sender.send_replace(line);
                    }
                });
            let restarted = crate::cli::serve::restart_daemon_for_tui(daemon, progress)
                .await
                .map(|outcome| {
                    tracing::info!(target: "tui.home", ?outcome, "daemon restart settled");
                })
                .map_err(|error| {
                    tracing::warn!(target: "tui.home", %error, "daemon restart failed");
                    format!("{error:#}")
                });
            _ = done.send(restarted);
        });
        self.home.set_offline_attention(
            crate::tui::dialogs::DaemonAttention::Restarting,
            Some("Starting restart"),
        );
        self.daemon_restart = Some(DaemonRestart { result, stage });
    }

    fn poll_daemon_restart(&mut self) -> bool {
        use crate::tui::dialogs::DaemonAttention;
        use tokio::sync::oneshot::error::TryRecvError;
        let Some(restart) = &mut self.daemon_restart else {
            return false;
        };
        let result = match restart.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => {
                if !restart.stage.has_changed().unwrap_or(false) {
                    return false;
                }
                let stage = restart.stage.borrow_and_update().clone();
                return self
                    .home
                    .set_offline_attention(DaemonAttention::Restarting, Some(&stage));
            }
            Err(TryRecvError::Closed) => Err("The restart was interrupted.".to_owned()),
        };
        self.daemon_restart = None;
        match result {
            Ok(()) => self.home.connect_runtime(),
            Err(message) => {
                self.home
                    .set_offline_attention(DaemonAttention::RestartFailed, Some(&message));
            }
        }
        true
    }

    fn request_dashboard_stop(&mut self) {
        let Some(request) = self.home.pending_dashboard_stop.take() else {
            return;
        };
        if self.dashboard_stop_request.is_some() || self.dashboard_stop.is_some() {
            return;
        }
        if matches!(request, DashboardStopRequest::OwnedLaunch) && self.dashboard_launch.is_none() {
            if let Some(serve) = &mut self.home.serve_view {
                serve.refuse_stop();
            }
            return;
        }
        self.dashboard_stop_request = Some(request);
        if let Some(serve) = &mut self.home.serve_view {
            serve.begin_stop();
        }
        self.home.session_feed.suspend_for_dashboard();
        self.home
            .set_sidebar_source(crate::tui::session_feed::SidebarSource::Connecting, None);
        self.start_dashboard_stop_if_ready();
    }

    fn start_dashboard_stop_if_ready(&mut self) {
        if self.dashboard_launch.is_some() || self.dashboard_stop.is_some() {
            return;
        }
        let Some(DashboardStopRequest::Operation(request)) = self.dashboard_stop_request.take()
        else {
            return;
        };
        self.home.dashboard_stop = Some(request.presentation());
        let (result, receiver) = tokio::sync::oneshot::channel();
        self.dashboard_stop = Some(receiver);
        let stop = request.run(&mut self.home.serve_jobs);
        tokio::spawn(async move {
            let stopped = stop.await.map_err(|error| {
                tracing::warn!(target: "tui.home", %error, "dashboard stop failed");
                "Stop did not complete. Inspect `aoe serve --status` before reconnecting or retrying.".to_owned()
            });
            _ = result.send(stopped);
        });
    }

    fn bind_owned_dashboard_stop(
        &mut self,
        target: Option<crate::cli::serve::TuiControlTarget>,
        launch: Option<crate::tui::dialogs::DashboardLaunch>,
    ) {
        if !matches!(
            self.dashboard_stop_request,
            Some(DashboardStopRequest::OwnedLaunch)
        ) {
            return;
        }
        if let (Some(target), Some(launch)) = (target, launch) {
            if let Some(serve) = &mut self.home.serve_view {
                serve.bind_stop_target(&target);
            }
            self.dashboard_stop_request =
                Some(DashboardStopRequest::Operation(launch.stop_request(target)));
        } else {
            self.finish_dashboard_stop(Err(
                "The owned dashboard launch settled without a verified stop context; Stop was not performed. Inspect `aoe serve --status` before retrying.".to_owned(),
            ));
        }
    }
    fn poll_dashboard_stop(&mut self) -> bool {
        let Some(receiver) = &mut self.dashboard_stop else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return false,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Err(
                "Stop was interrupted; inspect `aoe serve --status` before another action."
                    .to_owned(),
            ),
        };
        self.finish_dashboard_stop(result);
        true
    }

    fn finish_dashboard_stop(&mut self, result: Result<(), String>) {
        self.dashboard_stop = None;
        self.dashboard_stop_request = None;
        self.home.dashboard_stop = None;
        if let Some(serve) = &mut self.home.serve_view {
            serve.finish_stop(result.clone());
        }
        let message = result.err().unwrap_or_else(|| {
            "Daemon stopped by this TUI. Reconnect explicitly to start a local runtime.".to_owned()
        });
        self.home.set_sidebar_source(
            crate::tui::session_feed::SidebarSource::Disconnected,
            Some(&message),
        );
    }
    fn execute_action(
        &mut self,
        action: Action,
        terminal: &mut Terminal<TuiBackend>,
    ) -> Result<()> {
        let target = match &action {
            Action::AttachSession(id)
            | Action::AttachTerminal(id, _)
            | Action::SendMessage(id, _)
            | Action::EnterLiveSend(id)
            | Action::AttachToolSession(id, _)
            | Action::RunBackgroundToolSession(id, _)
            | Action::OpenStructuredView(id)
            | Action::SwitchSessionView(id)
            | Action::SmartRenameNow(id)
            | Action::StopSession(id) => Some(id),
            _ => None,
        };
        if target.is_some_and(|id| self.home.get_instance(id).is_some_and(|i| i.is_trashed())) {
            return Ok(());
        }
        match action {
            Action::StopDashboard => self.request_dashboard_stop(),
            Action::RestartDaemon(daemon) => self.restart_connected_daemon(daemon),
            Action::Quit => self.should_quit = true,
            Action::RecheckAgents => self.spawn_tool_detection(true),
            Action::AttachSession(id) => {
                self.attach_session(&id)?;
            }
            Action::AttachTerminal(id, mode) => {
                self.attach_terminal(&id, mode);
            }
            Action::EditFile(path) => {
                self.edit_file(&path)?;
            }
            Action::StopSession(id) => {
                if self.home.get_instance(&id).is_none() {
                    return Ok(());
                }
                if let Err(error) = self.home.submit_daemon_stop_via_ui(&id) {
                    self.home.info_dialog = Some(crate::tui::dialogs::InfoDialog::new(
                        "Stop failed",
                        &error.to_string(),
                    ));
                }
            }
            Action::SetTheme(name) => {
                self.set_theme(&name);
            }
            Action::SpawnUpdate(method, version) => {
                if self.update_status_rx.is_some() {
                    self.set_status("update already in progress");
                    return Ok(());
                }
                self.spawn_update(method, version)?;
            }
            Action::SetTransientStatus(text) => {
                self.set_status(text);
            }
            Action::SpawnImagePull(image) => {
                if self.pull.running() {
                    self.set_pull_status("image pull already in progress");
                    return Ok(());
                }
                self.start_pull(image);
            }
            Action::RetryOperation(intent) => {
                self.pending_operation_retry = Some(intent);
            }
            Action::SendMessage(id, message) => {
                let target = self.home.take_send_target();
                if let Some(feedback) = self.home.input_preparation_feedback(&id, &target) {
                    self.set_status(feedback);
                    self.draw(terminal)?;
                }
                // Boot the pane at the size it will be shown at, so entering
                // live send does not immediately reflow it.
                let boot_size = self.home.live_send_boot_size();
                if self
                    .home
                    .prepare_send_target(&id, target, message, boot_size)
                    .is_err()
                {
                    self.update_status = None;
                }
            }
            Action::EnterLiveSend(id) => {
                self.release_structured_input();
                let target = self.home.take_live_send_target();
                if let Some(feedback) = self.home.input_preparation_feedback(&id, &target) {
                    self.set_status(feedback);
                    self.draw(terminal)?;
                }
                let boot_size = self.home.live_send_boot_size();
                if let Err(error) = self.home.prepare_live_send_target(&id, target, boot_size) {
                    // The receipt carries the geometry the user will see, so the
                    // entry itself happens there; a refusal here only needs to
                    // drop the toast and explain.
                    self.update_status = None;
                    self.home.info_dialog = Some(crate::tui::dialogs::InfoDialog::new(
                        "Live send failed",
                        &error.to_string(),
                    ));
                }
            }
            Action::AttachToolSession(id, tool_name) => {
                self.attach_tool_session(&id, &tool_name);
            }
            Action::RunBackgroundToolSession(id, tool_name) => {
                self.run_background_tool_session(&id, &tool_name);
            }
            // These need the async loop, which drains them after this returns.
            Action::OpenStructuredView(id) => self.pending_structured_view_open = Some(id),
            Action::SwitchSessionView(id) => self.pending_view_switch = Some(id),
            Action::SmartRenameNow(id) => self.pending_smart_rename = Some(id),
        }
        Ok(())
    }

    /// Open the canonical row after creation.
    fn dispatch_new_session_attach(
        &mut self,
        session_id: &str,
        terminal: &mut Terminal<TuiBackend>,
    ) -> Result<()> {
        // The session can be deleted before its creation result lands.
        let Some(structured) = self
            .home
            .get_instance(session_id)
            .map(|inst| inst.is_structured())
        else {
            return Ok(());
        };
        if structured {
            self.pending_structured_view_open = Some(session_id.to_string());
            return Ok(());
        }
        self.execute_action(Action::EnterLiveSend(session_id.to_string()), terminal)
    }

    fn attach_session(&mut self, session_id: &str) -> Result<()> {
        let instance = match self.home.get_instance(session_id) {
            Some(inst) => inst.clone(),
            None => return Ok(()),
        };

        // Structured sessions have no tmux pane.
        if instance.is_structured() {
            return Ok(());
        }

        let tmux_session = instance.tmux_session()?;

        // Hook status and wrapper commands are stronger than shell detection
        // when deciding whether a running row needs an explicit restart.
        let exists = tmux_session.exists();
        let pane_dead = exists && tmux_session.is_pane_dead();
        let needs_restart = if !exists || pane_dead {
            true
        } else if crate::hooks::read_hook_status(&instance.id).is_some()
            || instance.has_command_override()
        {
            false
        } else {
            !instance.expects_shell() && tmux_session.is_pane_running_shell()
        };
        tracing::debug!(target: "tui.input",
            session_id,
            exists,
            pane_dead,
            needs_restart,
            "attach_session: restart decision"
        );
        // A row about to be started must not be one the user shelved: the
        // trashed/archived agent stays stopped, so refuse visibly and point at
        // the restore key instead of letting the runtime reject the start
        // (#4118). The predicate is this branch's own, so the Stopped case the
        // thin-client rework added to it is refused the same way.
        let starts_agent = needs_restart || instance.status == crate::session::Status::Stopped;
        if starts_agent && self.home.refuse_start_if_shelved(session_id) {
            return Ok(());
        }
        if starts_agent {
            // Warn once when the agent can't take the sandbox's custom instruction.
            if instance.is_sandboxed() {
                let has_instruction = instance
                    .sandbox_info
                    .as_ref()
                    .and_then(|s| s.custom_instruction.as_ref())
                    .is_some_and(|i| !i.is_empty());

                if has_instruction
                    && crate::agents::get_agent(&instance.tool)
                        .is_none_or(|a| a.instruction_flag.is_none())
                {
                    let config = Config::load_or_warn();
                    if !config.app_state.has_seen_custom_instruction_warning {
                        self.home.info_dialog = Some(
                            crate::tui::dialogs::InfoDialog::new(
                                "Custom Instruction Not Supported",
                                &format!(
                                    "'{}' does not support custom instruction injection. The session will launch without the custom instruction.",
                                    instance.tool
                                ),
                            ),
                        );
                        self.home.pending_attach_after_warning = Some(session_id.to_string());

                        // A failed write only means the warning may show again.
                        if let Err(e) = update_app_state(|state| {
                            state.has_seen_custom_instruction_warning = true;
                        }) {
                            tracing::warn!(
                                target: "tui.input",
                                error = %e,
                                "failed to persist has_seen_custom_instruction_warning"
                            );
                        }

                        return Ok(());
                    }
                }
            }

            let size = crate::terminal::get_size();
            if instance.status == crate::session::Status::Stopped {
                self.home.start_then_attach(session_id, size);
            } else {
                self.home.restart_then_attach(session_id, size, false);
            }
            return Ok(());
        }

        self.attach_live_session(session_id)
    }

    /// Attach to `session_id`'s running tmux pane and settle the row on return.
    fn attach_live_session(&mut self, session_id: &str) -> Result<()> {
        if !self.home.session_feed.native_interaction_available() {
            return Ok(());
        }
        let tmux_session = match self.home.get_instance(session_id) {
            Some(inst) => inst.tmux_session()?,
            None => return Ok(()),
        };
        let Some(suspension) = self.admit_terminal_handoff()? else {
            return Ok(());
        };
        // Undo manual preview sizing so the attaching client gets the full
        // terminal, and re-assert preview geometry afterwards.
        tmux_session.reset_size_to_latest_client();
        self.home.clear_preview_pane_sync(session_id);
        let attach_result =
            self.with_raw_mode_disabled(suspension, || tmux_session.attach_if(true, || Ok(())))?;

        self.needs_redraw = true;
        crate::tmux::refresh_session_cache();
        self.home.apply_session_feed_before_input();
        self.home.reload();
        self.home.try_present_reload_failure_dialog();
        self.home.clear_unread_on_view(session_id);
        self.home.stamp_last_accessed(session_id);
        self.home.select_session_by_id(session_id);

        if let Err(e) = attach_result {
            tracing::warn!(target: "tui.input", "tmux attach returned error: {}", e);
        }

        Ok(())
    }

    fn attach_terminal(&mut self, session_id: &str, mode: TerminalMode) {
        let sandboxed = self
            .home
            .get_instance(session_id)
            .is_some_and(|row| row.is_sandboxed());
        let target = if mode == TerminalMode::Container && sandboxed {
            crate::session::AuxiliaryTarget::Container { index: 0 }
        } else {
            crate::session::AuxiliaryTarget::Host { index: 0 }
        };
        self.prepare_native_attachment(
            session_id,
            crate::tui::home::panes::NativePane::Auxiliary(target),
        );
    }

    fn attach_tool_session(&mut self, session_id: &str, tool_name: &str) {
        self.prepare_native_attachment(
            session_id,
            crate::tui::home::panes::NativePane::Auxiliary(crate::session::AuxiliaryTarget::Tool {
                tool_name: tool_name.into(),
            }),
        );
    }

    fn prepare_native_attachment(&mut self, id: &str, pane: crate::tui::home::panes::NativePane) {
        use crate::tui::home::panes::PaneIntent;
        if let Err(error) = self.home.prepare_native_attachment(
            id,
            pane,
            crate::terminal::get_size(),
            PaneIntent::Attach,
        ) {
            self.home.info_dialog = Some(crate::tui::dialogs::InfoDialog::new(
                "Attachment failed",
                &error.to_string(),
            ));
        }
    }

    fn attach_native_target(
        &mut self,
        ready: crate::tui::home::ReadyNativeAttachment,
    ) -> Result<()> {
        let id = Some(ready.id.as_str());
        self.attach_tmux(&ready.tmux_name, None, ready.lease, id)
    }

    /// Full-screen attach, then back to `session`'s row if the pane belongs to one. See
    /// [`hand_over`] for `pane`.
    fn attach_tmux(
        &mut self,
        tmux_name: &str,
        pane: Option<crate::session::LegacyToolObservation>,
        lease: crate::tui::session_feed::NativeLease,
        session: Option<&str>,
    ) -> Result<()> {
        if !lease.is_valid() {
            return Ok(());
        }
        let Some(suspension) = self.admit_terminal_handoff()? else {
            return Ok(());
        };
        self.home
            .clear_preview_pane_sync(session.unwrap_or(tmux_name));
        let guard_environment = session.is_some();
        let attach_result = self.with_raw_mode_disabled(suspension, || {
            hand_over(tmux_name, pane.as_ref(), &lease, guard_environment)
        })?;
        self.needs_redraw = true;
        self.home.apply_session_feed_before_input();
        if let Some(id) = session {
            self.home.select_session_by_id(id);
        }
        if let Err(error) = attach_result {
            tracing::warn!(target: "tui.input", %error, "Native tmux attach failed");
            self.set_status(format!("Attach failed: {error}"));
        }
        Ok(())
    }

    fn run_background_tool_session(&mut self, session_id: &str, tool_name: &str) {
        let Some(project_path) = self
            .home
            .get_instance(session_id)
            .map(|i| i.project_path.as_str())
        else {
            self.set_status(format!("Tool '{tool_name}' failed: session not found"));
            return;
        };
        let Some(command) = self
            .home
            .tool_configs
            .get(tool_name)
            .map(|t| t.command.as_str())
        else {
            self.set_status(format!("Tool '{tool_name}' is not configured"));
            return;
        };
        let status = match spawn_background_tool(session_id, tool_name, project_path, command) {
            Ok(()) => format!("Started background tool: {tool_name}"),
            Err(e) => format!("Failed to start background tool '{tool_name}': {e}"),
        };
        self.set_status(status);
    }

    fn edit_file(&mut self, path: &std::path::Path) -> Result<()> {
        let Some(suspension) = self.admit_terminal_handoff()? else {
            return Ok(());
        };
        let editor = std::env::var("EDITOR")
            .ok()
            .or_else(|| {
                ["vim", "nano"]
                    .into_iter()
                    .find(|name| {
                        std::process::Command::new(name)
                            .arg("--version")
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .is_ok()
                    })
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "vim".to_string());

        let path = path.to_owned();
        let editor_clone = editor.clone();
        let status = self.with_raw_mode_disabled(suspension, move || {
            let mut cmd = std::process::Command::new(&editor_clone);
            cmd.arg(&path);
            // SIG_IGN from `IgnoreSignalsGuard` would survive exec.
            #[cfg(unix)]
            crate::process::reset_signals_on_exec(&mut cmd);
            cmd.status()
        })?;

        self.needs_redraw = true;

        if let Some(ref mut diff_view) = self.home.diff_view {
            diff_view.refresh_files();
        }

        if let Err(e) = status {
            tracing::warn!(target: "tui.input", "Editor '{}' returned error: {}", editor, e);
        }

        Ok(())
    }
}

/// Give the terminal to `tmux_name`. With `pane`, not to a later session with the same name. The
/// home terminal also refuses when tmux can't tell, or its shell ended.
pub(in crate::tui) fn hand_over(
    tmux_name: &str,
    pane: Option<&crate::session::LegacyToolObservation>,
    lease: &crate::tui::session_feed::NativeLease,
    guard_environment: bool,
) -> Result<()> {
    // Whether tmux confirmed the pane. The permission comes last, as it can be revoked while tmux
    // answers.
    let check = || -> Result<bool> {
        let same = match pane {
            None => None,
            Some(pane) if tmux_name.starts_with(crate::tmux::PAGE_PREFIX) => {
                crate::tmux::utils::input_pane(tmux_name).map(|current| current == *pane)
            }
            Some(pane) => Some(crate::tmux::utils::is_input_pane(tmux_name, pane)?),
        };
        anyhow::ensure!(
            same != Some(false),
            "its program ended or was started again"
        );
        anyhow::ensure!(lease.is_valid(), "Native interaction permission revoked");
        Ok(same.is_some())
    };
    let confirmed = check()?;
    let target: &str = match pane {
        // No later session on this tmux server gets this ID.
        Some(pane) if confirmed => &pane.identity.session_id,
        _ => tmux_name,
    };
    let target = crate::tmux::Session::from_name(target);
    target.reset_size_to_latest_client();
    target.attach_if(guard_environment, || check().map(drop))
}

fn spawn_background_tool(
    session_id: &str,
    tool_name: &str,
    working_dir: &str,
    command: &str,
) -> Result<()> {
    if command.trim().is_empty() {
        anyhow::bail!("Tool '{}' has no command configured", tool_name);
    }

    let shell = crate::session::environment::user_shell();
    let mut child_command = std::process::Command::new(&shell);
    child_command
        .arg("-c")
        .arg(command)
        .current_dir(working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        child_command.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

        child_command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let child = child_command.spawn().with_context(|| {
        format!(
            "spawn background tool '{}' with shell '{}'",
            tool_name, shell
        )
    })?;
    wait_for_background_tool(session_id, tool_name, child);
    Ok(())
}

fn wait_for_background_tool(session_id: &str, tool_name: &str, mut child: std::process::Child) {
    let session_id = session_id.to_string();
    let tool_name = tool_name.to_string();
    std::thread::spawn(move || match child.wait() {
        Ok(status) if status.success() => {
            tracing::debug!(
                target: "tui.tools",
                session_id = %session_id,
                tool = %tool_name,
                status = %status,
                "background tool exited"
            );
        }
        Ok(status) => {
            tracing::warn!(
                target: "tui.tools",
                session_id = %session_id,
                tool = %tool_name,
                status = %status,
                "background tool exited unsuccessfully"
            );
        }
        Err(e) => {
            tracing::warn!(
                target: "tui.tools",
                session_id = %session_id,
                tool = %tool_name,
                error = %e,
                "failed waiting for background tool"
            );
        }
    });
}

pub(super) enum DashboardStopRequest {
    OwnedLaunch,
    Operation(crate::tui::dialogs::ServeStopRequest),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    StopDashboard,
    /// Restart the connected, older Daemon from Connections.
    RestartDaemon(crate::daemon::DaemonIncarnation),
    Quit,
    RecheckAgents,
    AttachSession(String),
    AttachTerminal(String, TerminalMode),
    EditFile(PathBuf),
    StopSession(String),
    SetTheme(String),
    SpawnUpdate(crate::update::install::InstallMethod, String),
    SetTransientStatus(String),
    /// Deferred so the loop can show "pulling…" first.
    SpawnImagePull(String),
    /// Deferred so the loop can show "Reviving..." before `ensure_pane_ready`.
    SendMessage(String, String),
    RetryOperation(OperationRetryIntent),
    EnterLiveSend(String),
    /// (session id, tool name indexing `Config.tools`).
    AttachToolSession(String, String),
    /// Run a tool command detached in the session's workdir.
    RunBackgroundToolSession(String, String),
    // Stashed for the async loop.
    OpenStructuredView(String),
    SwitchSessionView(String),

    SmartRenameNow(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OperationRetryIntent {
    pub session_id: String,
    pub text: String,
    pub expected: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::image_pull::PullState;
    use crate::tui::home::update_bar::PullLine;
    use crate::tui::home::PendingStructuredInput;

    #[cfg(unix)]
    mod confirmation_presentation;

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn child_handoff_restores_real_raw_input_before_blocked_screen_controls() {
        use crate::test_pty::private_terminal;
        use crate::tui::terminal_output::install_test_output;
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        fn input_snapshot() -> String {
            let mut modes = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: fd 0 belongs to this private controlling PTY; output storage is valid.
            let result = unsafe { libc::tcgetattr(libc::STDIN_FILENO, modes.as_mut_ptr()) };
            let modes = if result == 0 {
                // SAFETY: tcgetattr initialized the structure above.
                let modes = unsafe { modes.assume_init() };
                Ok((
                    modes.c_iflag,
                    modes.c_oflag,
                    modes.c_cflag,
                    modes.c_lflag,
                    modes.c_cc[libc::VMIN],
                    modes.c_cc[libc::VTIME],
                ))
            } else {
                Err(std::io::Error::last_os_error())
            };
            // SAFETY: these queries inspect the owned fd without changing flags or consuming input.
            let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) };
            let flags = if flags < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(flags)
            };
            // SAFETY: querying the private controlling terminal changes no terminal state.
            let foreground = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
            let foreground = if foreground < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(foreground)
            };
            // SAFETY: getpgrp has no pointers and only queries this private process.
            let process_group = unsafe { libc::getpgrp() };
            let mut unread = 0;
            // SAFETY: FIONREAD writes an integer count and never consumes the queued test byte.
            let result =
                unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD as _, &mut unread) };
            let unread = if result < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(unread)
            };
            format!(
                "fd0 termios(iflag,oflag,cflag,lflag,VMIN,VTIME)={modes:?}; F_GETFL={flags:?}; O_NONBLOCK={:?}; foreground_pgrp={foreground:?}; process_pgrp={process_group}; FIONREAD={unread:?}",
                flags.as_ref().map(|flags| *flags & libc::O_NONBLOCK != 0)
            )
        }
        if let Some(directory) = std::env::var_os("AOE_TEST_CONTROL_RESTORE_CHILD") {
            use std::os::unix::fs::OpenOptionsExt;
            let directory = std::path::PathBuf::from(directory);
            let failure = directory.join("panic");
            let mut diagnostics = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&failure)
                .unwrap();
            std::panic::set_hook(Box::new(move |info| {
                if let Ok(mut output) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&failure)
                {
                    _ = writeln!(output, "panic: {info}");
                }
            }));
            let _home = crate::session::test_support::isolate_app_dir_at(&directory.join("home"));
            crate::session::get_profile_dir("test").unwrap();
            let slave = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open("/dev/tty")
                .unwrap();
            let mut control = slave.try_clone().unwrap();
            let (_output_guard, _) = install_test_output(slave);
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                true,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            app.home.pending_paste = Some("kept draft".into());
            let mut terminal = output_test_terminal();
            crossterm::terminal::enable_raw_mode().unwrap();
            app.event_stream = Some(EventStream::new());
            let suspension = app.admit_terminal_handoff().unwrap().unwrap();
            let marker = directory.join("child-count");
            let result = app
                .with_raw_mode_disabled(suspension, || {
                    let status = std::process::Command::new("/bin/sh")
                        .args(["-c", "printf child >> \"$1\"", "controlled-child"])
                        .arg(&marker)
                        .status()
                        .unwrap();
                    std::fs::write(directory.join("pause-drainer"), b"ready").unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !directory.join("drainer-stopped").exists() {
                        assert!(std::time::Instant::now() < deadline, "drainer did not stop");
                        std::thread::yield_now();
                    }
                    // Keep output running: input must work with a naturally full queue,
                    // independently of TCOOFF and platform-specific IXANY behavior.
                    loop {
                        match control.write(&[b'?'; 4096]) {
                            Ok(0) => panic!("private terminal closed while filling"),
                            Ok(_) => assert!(std::time::Instant::now() < deadline),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(error) => panic!("fill private terminal: {error}"),
                        }
                    }
                    std::fs::write(directory.join("output-paused"), b"ready").unwrap();
                    status
                })
                .unwrap();
            std::fs::write(directory.join("handoff-returned"), b"ready").unwrap();
            assert!(result.success());
            assert!(crossterm::terminal::is_raw_mode_enabled().unwrap());
            assert!(app.event_stream.is_some());
            assert_eq!(app.home.pending_paste.as_deref(), Some("kept draft"));
            app.draw(&mut terminal).unwrap();
            assert!(!app.home.presentation_ready);
            std::fs::write(directory.join("waiting-input"), b"ready").unwrap();
            writeln!(diagnostics, "before input wait: {}", input_snapshot()).unwrap();
            let input_result = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = app.event_stream.as_mut().unwrap().next().await;
                    writeln!(diagnostics, "EventStream yielded: {event:?}").unwrap();
                    match event {
                        Some(Ok(Event::Key(key))) if key.code == KeyCode::Char('x') => break,
                        Some(Ok(_)) => {}
                        Some(Err(error)) => panic!("private terminal input failed: {error}"),
                        None => panic!("private terminal input stream ended"),
                    }
                }
            })
            .await;
            if input_result.is_err() {
                writeln!(diagnostics, "input timeout: {}", input_snapshot()).unwrap();
            }
            input_result.unwrap();
            assert_eq!(std::fs::read(&marker).unwrap(), b"child");
            std::fs::write(directory.join("input-ack"), b"ready").unwrap();
            let mut refresh = tokio::time::interval(Duration::from_millis(10));
            tokio::time::timeout(Duration::from_secs(5), async {
                while !app.home.presentation_ready {
                    refresh.tick().await;
                    app.draw(&mut terminal).unwrap();
                }
            })
            .await
            .unwrap();
            assert!(result.success());
            assert_eq!(std::fs::read(marker).unwrap(), b"child");
            crossterm::terminal::disable_raw_mode().unwrap();
            std::fs::write(directory.join("proof"), b"raw-input-and-screen-restored").unwrap();
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let (mut master, slave) = private_terminal();
        let mut input = master.try_clone().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!(
                    "{}::child_handoff_restores_real_raw_input_before_blocked_screen_controls",
                    module_path!().split_once("::").unwrap().1
                ),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("AOE_TEST_CONTROL_RESTORE_CHILD", directory.path())
            .stdin(std::process::Stdio::from(slave.try_clone().unwrap()))
            .stdout(std::process::Stdio::from(slave.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: the child executes only async-signal-safe syscalls before exec.
        // Its controlling terminal is this private PTY, never the user's terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(command);
        drop(slave);
        let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = stopped.clone();
        let drain_directory = directory.path().to_path_buf();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut scratch = [0; 4096];
            loop {
                if drain_directory.join("pause-drainer").exists()
                    && !drain_directory.join("input-ack").exists()
                    && !done.load(std::sync::atomic::Ordering::Acquire)
                {
                    std::fs::write(drain_directory.join("drainer-stopped"), b"ready").unwrap();
                    while !drain_directory.join("input-ack").exists()
                        && !done.load(std::sync::atomic::Ordering::Acquire)
                    {
                        std::thread::yield_now();
                    }
                }
                match master.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(count) => bytes.extend_from_slice(&scratch[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if done.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        std::thread::yield_now();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                    Err(error) => panic!("read child PTY: {error}"),
                }
            }
            bytes
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut sent = false;
        let mut input_error = None;
        let status = loop {
            if !sent && directory.path().join("waiting-input").exists() {
                match input.write(b"x") {
                    Ok(1) => sent = true,
                    Ok(_) => break None,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        input_error = Some(error);
                        break None;
                    }
                }
            }
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::yield_now();
        };
        let mut kill_error = None;
        if status.is_none() {
            kill_error = child.kill().err();
            let reap_deadline = std::time::Instant::now() + Duration::from_secs(5);
            while child.try_wait().unwrap().is_none() && std::time::Instant::now() < reap_deadline {
                std::thread::yield_now();
            }
        }
        drop(input);
        stopped.store(true, std::sync::atomic::Ordering::Release);
        let emitted = reader.join().unwrap();
        assert!(
            status.is_some_and(|status| status.success()),
            "child failed (backpressured={}, handoff_returned={}, waiting_input={}, sent={sent}, input_error={input_error:?}, kill_error={kill_error:?}, private_child_panic={:?}): {}",
            directory.path().join("output-paused").exists(),
            directory.path().join("handoff-returned").exists(),
            directory.path().join("waiting-input").exists(),
            std::fs::read_to_string(directory.path().join("panic")),
            String::from_utf8_lossy(&emitted)
        );
        assert!(
            sent,
            "private raw input was exercised before the output drainer resumed"
        );
        assert_eq!(
            std::fs::read(directory.path().join("proof")).unwrap(),
            b"raw-input-and-screen-restored"
        );
        assert_eq!(
            std::fs::read(directory.path().join("child-count")).unwrap(),
            b"child"
        );
        assert!(emitted
            .windows(b"\x1b[?1049h".len())
            .any(|bytes| bytes == b"\x1b[?1049h"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn embedded_pending_frame_cannot_authorize_a_replacement_approval() {
        use crate::test_pty::{drain_terminal, private_terminal, read_terminal_until};
        use crate::tui::structured_view::{
            approval_sink_for_test, approval_update_for_test,
            embedded::{EmbeddedEvent, EmbeddedView},
            SocketEvent,
        };
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, resume_terminal},
        };
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut row =
            crate::session::Instance::new("approval presentation", home.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.source_profile = "test".into();
        crate::session::Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })
            .unwrap();
        let (endpoint, calls, server) = approval_sink_for_test().await;
        let mut view = EmbeddedView::for_test(&row.id, Some(endpoint));
        view.apply_event(EmbeddedEvent::Socket(SocketEvent::Message(Some(Ok(
            approval_update_for_test("approval-A", 1),
        )))))
        .await;
        view.activate();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.home.selected_session = Some(row.id.clone());
        app.home.structured_preview = Some(view);
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_guard, _) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        let mut emitted = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
            if app.home.presentation_ready {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
        read_terminal_until(&mut master, &mut emitted, b"approval-A");
        fn visible_allow(app: &mut App) -> (u16, u16) {
            let view = app.home.structured_preview.as_mut().unwrap();
            view.handle_hover(0, 0);
            for row in 0..40 {
                for col in 0..200 {
                    if view.handle_hover(col, row) {
                        return (col, row);
                    }
                }
            }
            panic!("visible approval has no actionable Allow button");
        }
        let allow = visible_allow(&mut app);
        block_terminal(&mut control);
        crate::tui::terminal_output::request_redraw();
        app.draw(&mut terminal).unwrap();
        assert!(app.pending_presentation.is_some());
        app.home
            .structured_preview
            .as_mut()
            .unwrap()
            .apply_event(EmbeddedEvent::Socket(SocketEvent::Message(Some(Ok(
                approval_update_for_test("approval-B", 2),
            )))))
            .await;
        resume_terminal(&control);
        while app.pending_presentation.is_some() {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
        }
        assert!(!app.home.presentation_ready);
        let click = |(column, row)| {
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let view = app.home.structured_preview.as_mut().unwrap();
        view.handle_event(click(allow)).await.unwrap();
        view.handle_event(Event::Key(KeyEvent::from(KeyCode::Char('a'))))
            .await
            .unwrap();
        view.handle_event(Event::Paste("typed while pending".into()))
            .await
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());
        loop {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
            if app.home.presentation_ready {
                break;
            }
        }
        let allow = visible_allow(&mut app);
        app.home
            .structured_preview
            .as_mut()
            .unwrap()
            .handle_event(click(allow))
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), ["approval-B"]);
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .unwrap()
                .composer_text(),
            "typed while pending"
        );
        server.abort();
        _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn admitted_but_backpressured_handoff_controls_refuse_children_and_keep_input() {
        use crate::test_pty::{drain_terminal, private_terminal, read_terminal_until};
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, resume_terminal},
        };
        use std::os::unix::fs::PermissionsExt;
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let marker = home.path().join("editor-started");
        let editor = home.path().join("controlled-editor");
        std::fs::write(
            &editor,
            format!("#!/bin/sh\nprintf child > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _editor = crate::session::test_support::EnvGuard::set(&[("EDITOR", editor)]);
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.home.pending_paste = Some("unsubmitted input".into());
        let raw_before = crossterm::terminal::is_raw_mode_enabled().unwrap();
        let stream_before = app.event_stream.is_some();
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_guard, _) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        block_terminal(&mut control);
        // No OSC owner and no pending frame: suspend admission succeeds; the
        // following real control transaction, not its mutex, is backpressured.
        app.execute_action(Action::EditFile(home.path().join("file.rs")), &mut terminal)
            .unwrap();
        assert!(!app.should_quit);
        assert_eq!(app.home.pending_paste.as_deref(), Some("unsubmitted input"));
        assert_eq!(app.event_stream.is_some(), stream_before);
        assert_eq!(
            crossterm::terminal::is_raw_mode_enabled().unwrap(),
            raw_before
        );
        assert!(!marker.exists());
        resume_terminal(&control);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut emitted = Vec::new();
        while !app.home.presentation_ready {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
        }
        read_terminal_until(&mut master, &mut emitted, b"\x1b[?1049h");
        let leave = emitted
            .windows(b"\x1b[?1049l".len())
            .position(|bytes| bytes == b"\x1b[?1049l")
            .unwrap();
        let restore = emitted
            .windows(b"\x1b[?1049h".len())
            .position(|bytes| bytes == b"\x1b[?1049h")
            .unwrap();
        assert!(leave < restore);
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    fn output_test_terminal() -> Terminal<TuiBackend> {
        Terminal::with_options(
            crate::tui::hyperlink::HyperlinkBackend::new(
                crate::tui::terminal_output::Output::default(),
                Default::default(),
            ),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 200, 40)),
            },
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn busy_clipboard_allows_native_start_and_restart_but_refuses_editor() {
        use crate::daemon::SessionMutation;
        use crate::session::{Instance, Status, View};
        use crate::test_pty::{drain_terminal, private_terminal};
        use crate::tui::home::tests::fixture_snapshot;
        use crate::tui::session_feed::{SessionFeedResult, SessionRequest};
        use crate::tui::terminal_output::install_test_output;
        use std::os::unix::fs::PermissionsExt;
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let marker = home.path().join("editor-started");
        let editor = home.path().join("controlled-editor");
        std::fs::write(
            &editor,
            format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _editor = crate::session::test_support::EnvGuard::set(&[("EDITOR", editor)]);
        let mut stopped = Instance::new("stopped", home.path().to_str().unwrap());
        stopped.runtime = View::Terminal;
        stopped.status = Status::Stopped;
        let mut missing = Instance::new("missing pane", home.path().to_str().unwrap());
        missing.runtime = View::Terminal;
        let ids = [stopped.id.clone(), missing.id.clone()];
        crate::session::Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![stopped.clone(), missing.clone()];
                Ok(())
            })
            .unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let feed = &mut app.home.session_feed;
        let snapshot = std::sync::Arc::new(fixture_snapshot(vec![], "test", "test", 1));
        feed.publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        feed.mark_snapshot_applied(snapshot);
        let mut capture = feed.capture_request_driver_for_test();
        app.home.pending_paste = Some("unsubmitted input".into());
        let (mut master, slave) = private_terminal();
        let (_output_guard, output) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let clipboard = std::thread::spawn(move || {
            output.osc52(
                Duration::from_secs(5),
                &tokio_util::sync::CancellationToken::new(),
                |writer| {
                    writer.write_all(b"\x1b]52;c;")?;
                    writer.flush()?;
                    entered.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                    writer.write_all(b"\x07")
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for (index, id) in ids.into_iter().enumerate() {
            app.execute_action(Action::AttachSession(id.clone()), &mut terminal)
                .unwrap();
            let request = capture().expect("a start or restart should not need terminal admission");
            assert_eq!(request.id, id);
            assert!(matches!(
                (index, request.request),
                (0, SessionRequest::StartAgent { .. })
                    | (1, SessionRequest::Mutation(SessionMutation::Restart(_)))
            ));
        }
        assert!(capture().is_none());
        app.execute_action(Action::EditFile(home.path().join("file.rs")), &mut terminal)
            .unwrap();
        assert!(!app.should_quit);
        assert_eq!(app.home.pending_paste.as_deref(), Some("unsubmitted input"));
        assert!(app.update_status.as_ref().unwrap().text.contains("retry"));
        assert!(
            !marker.exists(),
            "editor must not launch before terminal admission"
        );
        release.send(()).unwrap();
        clipboard.join().unwrap().unwrap();
        let mut emitted = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !emitted.ends_with(b"\x07") {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            std::thread::yield_now();
        }
        assert!(emitted
            .windows(b"\x1b]52;c;\x07".len())
            .any(|bytes| bytes == b"\x1b]52;c;\x07"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn serve_native_selection_commits_mouse_mode_only_after_actual_frame_output() {
        use crate::test_pty::{drain_terminal, private_terminal};
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, resume_terminal},
        };
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.mouse_capture_allowed = true;
        app.mosh_active = false;
        app.mouse_captured = false;
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_output_guard, _) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        assert!(!app.home.wants_text_selection());
        let mut emitted = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        app.draw(&mut terminal).unwrap();
        while !app.home.presentation_ready {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
        }
        crate::test_pty::read_terminal_until(&mut master, &mut emitted, b"\x1b[?1000h");
        assert!(
            app.mouse_captured,
            "capture was actually emitted before opening Serve"
        );
        emitted.clear();
        app.home.serve_view = Some(crate::tui::dialogs::ServeView::new(
            &mut app.home.serve_jobs,
        ));
        assert!(app.home.wants_text_selection());
        block_terminal(&mut control);
        app.draw(&mut terminal).unwrap();
        assert!(app.pending_presentation.is_some());
        assert!(
            app.mouse_captured,
            "capturing an unsent disable is not emission"
        );
        assert!(!app.home.presentation_ready);
        resume_terminal(&control);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !app.home.presentation_ready {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
        }
        crate::test_pty::read_terminal_until(&mut master, &mut emitted, b"\x1b[?1000l");
        assert!(!app.mouse_captured);
        assert!(emitted
            .windows(b"\x1b[?1000l".len())
            .any(|bytes| bytes == b"\x1b[?1000l"));
    }

    /// An app whose selected row is a previewable structured session, with the
    /// row's id so a mount can name it.
    fn app_on_a_structured_row() -> (App, crate::session::test_support::AppDirGuard, String) {
        let (app, guard, ids) = app_on_two_structured_rows();
        (app, guard, ids[0].clone())
    }

    /// Two structured rows, with the first selected.
    fn app_on_two_structured_rows() -> (App, crate::session::test_support::AppDirGuard, Vec<String>)
    {
        use crate::session::{GroupTree, Instance, Storage, View};
        let guard = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut rows = Vec::new();
        for title in ["first", "second"] {
            let cwd = std::env::temp_dir().join(title);
            let mut inst = Instance::new(title, &cwd.to_string_lossy());
            inst.runtime = View::Structured;
            inst.source_profile = "test".into();
            rows.push(inst);
        }
        Storage::new_unwatched("test")
            .unwrap()
            .update(|instances, groups| {
                *instances = rows.clone();
                *groups = GroupTree::new_with_groups(instances, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            false,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();

        app.home.sidebar_source = crate::tui::session_feed::SidebarSource::Daemon;
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        app.home.selected_session = Some(ids[0].clone());
        assert_eq!(
            app.home.selected_structured_session(),
            Some(ids[0].clone()),
            "fixture must select a previewable structured row"
        );
        (app, guard, ids)
    }

    /// Seeking through the list must not wait on the preview: the connect runs
    /// on its own task, and this poll installs it only once it lands on the row
    /// that is still selected.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_structured_mount_lands_off_the_event_loop() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();

        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.home.structured_preview_pending = true;
        assert!(!app.poll_structured_mount(), "still connecting");
        assert!(app.structured_mount.is_some(), "the mount stays queued");
        assert!(app.home.structured_preview.is_none());

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount(), "the landed mount redraws");
        assert_eq!(
            app.home.structured_preview.as_ref().map(|v| v.session_id()),
            Some(id.as_str())
        );
        assert!(
            !app.home.structured_preview_pending,
            "the placeholder must clear once the transcript is mounted"
        );
    }

    /// A completion for a row the user already left must not clear the
    /// debounce and loading flag of the row they are on now.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stale_completion_leaves_the_new_rows_pending_mount_alone() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((ids[0].clone(), rx));
        app.home.selected_session = Some(ids[1].clone());
        app.preview_mount_pending = Some((ids[1].clone(), std::time::Instant::now()));
        app.home.structured_preview_pending = true;

        assert!(tx.send(Ok(EmbeddedView::for_test(&ids[0], None))).is_ok());
        assert!(app.poll_structured_mount(), "the stale mount is consumed");

        assert_eq!(
            app.preview_mount_pending
                .as_ref()
                .map(|(pending, _)| pending.as_str()),
            Some(ids[1].as_str()),
            "the row now selected keeps its debounce"
        );
        assert!(
            app.home.structured_preview_pending,
            "and its loading placeholder"
        );
    }

    /// Enter on a row whose mount is already connecting must not start a second
    /// blocking connect: it hands the row over when that mount lands.
    #[tokio::test]
    #[serial_test::serial]
    async fn enter_hands_over_an_in_flight_mount_instead_of_reconnecting() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));

        app.open_structured_view(&id).await.unwrap();

        assert!(
            app.structured_mount.is_some(),
            "the in-flight mount stays the only connect"
        );
        assert_eq!(
            app.home.structured_mount_activate.as_deref(),
            Some(id.as_str())
        );

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        assert!(app.home.structured_mount_activate.is_none());
        assert!(
            app.home
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active()),
            "the landed mount takes the screen Enter asked for"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn operation_retry_preserves_refused_input_but_does_not_restore_uncertain_delivery() {
        use crate::acp::client::HttpError;

        let (mut app, _guard, id) = app_on_a_structured_row();
        let intent = |text: &str| OperationRetryIntent {
            session_id: id.clone(),
            text: text.into(),
            expected: "exact-target".into(),
        };
        app.report_operation_retry_error(intent("unsent"), HttpError::RecoveryRetryRefused);
        assert!(app.home.pending_paste.is_none());
        assert!(app.home.send_message_dialog.is_none());
        assert_eq!(
            app.home.operation_retry_drafts.remove(&id).as_deref(),
            Some("unsent"),
        );

        app.report_operation_retry_error(intent("maybe sent"), HttpError::Transport);
        assert!(!app.home.operation_retry_drafts.contains_key(&id));
        assert!(app.home.send_message_dialog.is_none());
        let message = app.home.info_dialog.as_ref().unwrap().message();
        assert!(message.contains("unconfirmed delivery (read-only copy)"));
        assert!(message.ends_with("maybe sent"));

        app.report_operation_retry_error(
            intent("session disappeared"),
            HttpError::SessionNotFound("private-session-id".into()),
        );
        let message = app.home.info_dialog.as_ref().unwrap().message();
        assert!(message.starts_with("This session is no longer available."));
        assert!(!message.contains("private-session-id"));

        app.report_operation_retry_error(
            intent("unreadable input box"),
            HttpError::Server {
                status: reqwest::StatusCode::CONFLICT,
                body: "input_line_unreadable".into(),
            },
        );
        assert_eq!(
            app.home.operation_retry_drafts.remove(&id).as_deref(),
            Some("unreadable input box"),
        );
        let message = app.home.info_dialog.as_ref().unwrap().message();
        assert!(message.contains(crate::tmux::InputLine::UNREADABLE_MESSAGE));
        assert!(!message.contains("unconfirmed delivery"));
    }

    /// Paste or dictation typed while a mount was connecting must reach the
    /// composer once that mount hands the screen over.
    #[tokio::test]
    #[serial_test::serial]
    async fn paste_buffered_for_enter_lands_when_the_mount_hands_over() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.home.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(Vec::new(), "typed while connecting".to_owned()),
        );

        app.open_structured_view(&id).await.unwrap();
        assert_eq!(
            app.home.structured_mount_activate.as_deref(),
            Some(id.as_str())
        );

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        assert_eq!(
            app.home.structured_paste_drain.as_deref(),
            Some(id.as_str()),
            "the landed mount names its row for the run loop to drain"
        );
        app.drain_structured_paste().await;

        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .map(|view| view.composer_text()),
            Some("typed while connecting".to_owned()),
            "the buffered paste reaches the view Enter opened"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_settlement_shows_new_draft_before_prompt_channel_is_ready() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (receipt_tx, receipt_rx) = tokio::sync::oneshot::channel();
        app.home.fresh_restart_in_flight.insert(
            id.clone(),
            (
                receipt_rx,
                Some(PendingStructuredInput::from_parts(
                    Vec::new(),
                    "old draft".into(),
                )),
            ),
        );
        let (mount_tx, mount_rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), mount_rx));
        app.open_structured_view(&id).await.unwrap();
        app.route_pasted_text("new submission").await;
        assert!(app.hold_key_for_pending_structured_view(&KeyEvent::from(KeyCode::Enter)));
        app.route_pasted_text("new draft").await;
        assert!(mount_tx
            .send(Ok(EmbeddedView::offline_for_test(&id, None)))
            .is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .unwrap()
                .composer_text(),
            ""
        );

        drop(receipt_tx);
        app.home.apply_restart_results();
        app.drain_structured_paste().await;

        let view = app.home.structured_preview.as_ref().unwrap();
        assert!(!view.can_submit_prompt_intent());
        assert_eq!(view.composer_text(), "new draft");
        assert!(view.submitted_prompts().is_empty());
        assert_eq!(
            app.home.pending_paste_for_structured_view[&id].text(),
            "new submission",
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_reply_loss_replays_only_post_request_input() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (receipt_tx, receipt_rx) = tokio::sync::oneshot::channel();
        app.home.fresh_restart_in_flight.insert(
            id.clone(),
            (
                receipt_rx,
                Some(PendingStructuredInput::from_parts(
                    vec!["old submission".into()],
                    "old draft".into(),
                )),
            ),
        );
        let (mount_tx, mount_rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), mount_rx));
        app.open_structured_view(&id).await.unwrap();
        app.route_pasted_text("new submission").await;
        assert!(app.hold_key_for_pending_structured_view(&KeyEvent::from(KeyCode::Enter)));

        assert!(mount_tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;
        app.route_pasted_text("new draft").await;
        assert!(app
            .home
            .structured_preview
            .as_ref()
            .unwrap()
            .submitted_prompts()
            .is_empty());

        drop(receipt_tx);
        app.home.apply_restart_results();
        app.drain_structured_paste().await;

        let view = app.home.structured_preview.as_ref().unwrap();
        assert_eq!(view.submitted_prompts(), ["new submission"]);
        // The fake daemon refuses the new submit and leaves it with the later draft.
        assert_eq!(view.composer_text(), "new submission\nnew draft");
    }

    /// A click on the row, or a double-click on its pane, goes live without a pane click.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn going_live_ends_the_claim_of_a_connecting_structured_view() {
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (_tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();
        assert!(app.home.structured_mount_activate.is_some());
        let (_master, slave) = crate::test_pty::private_terminal();
        let (_output_guard, _) = crate::tui::terminal_output::install_test_output(slave);
        let mut terminal = output_test_terminal();

        app.home.view_mode = crate::tui::home::ViewMode::Terminal;
        app.execute_action(Action::EnterLiveSend(id), &mut terminal)
            .unwrap();
        assert!(app.home.structured_mount_activate.is_none());
    }

    /// Keys typed while the mount Enter asked for is still connecting belong to
    /// the composer, not to Home: `q` must not quit.
    #[tokio::test]
    #[serial_test::serial]
    async fn typing_while_enter_connects_is_held_for_the_composer() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        let backend = crate::tui::hyperlink::HyperlinkBackend::new(
            crate::tui::terminal_output::Output::default(),
            Default::default(),
        );
        let mut terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 40)),
            },
        )
        .unwrap();

        app.open_structured_view(&id).await.unwrap();
        assert_eq!(
            app.home.structured_mount_activate.as_deref(),
            Some(id.as_str())
        );

        for c in ['q', 'u', 'i', 't'] {
            app.handle_key(KeyEvent::from(KeyCode::Char(c)), &mut terminal)
                .await
                .unwrap();
        }
        app.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut terminal,
        )
        .await
        .unwrap();
        assert!(!app.should_quit, "`q` must be composer text, not Quit");

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount Enter asked for is on screen");
        assert_eq!(
            view.submitted_prompts(),
            ["quit".to_string()],
            "the keys reach the view Enter opened, and Enter is not kept as a newline"
        );
        assert!(
            view.toast_text().is_some(),
            "the Enter submits the draft it restores instead of leaving it unsent"
        );
        // The fake daemon refuses, so the prompt is back in the composer.
        assert_eq!(view.composer_text(), "quit");
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
    }

    /// A background mount owns input only when the user explicitly opened
    /// its composer, even while the selected display is Terminal.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_view_send_waits_for_the_structured_input_owner_before_runtime_confirmation() {
        use crate::daemon::SessionMutation;
        use crate::tui::home::tests::fixture_snapshot;
        use crate::tui::session_feed::SessionFeedResult;
        use crate::tui::structured_view::embedded::EmbeddedView;
        for activate in [false, true] {
            let (mut app, _guard, ids) = app_on_two_structured_rows();
            let (owner, other) = (&ids[0], &ids[1]);
            let rows = app
                .home
                .instances()
                .map(crate::server::api::sessions::session_response_from_instance)
                .collect();
            let mut driver = app.home.session_feed.capture_request_driver_for_test();
            app.home
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(
                    fixture_snapshot(rows, "test", "test", 2),
                )));
            app.home.apply_session_feed();
            app.home.select_session_by_id(owner);
            assert_eq!(
                app.home.selected_structured_session().as_deref(),
                Some(owner.as_str())
            );
            app.home.view_mode = crate::tui::home::ViewMode::Terminal;
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.structured_mount = Some((owner.clone(), rx));
            app.home.structured_preview_pending = true;
            app.home
                .session_feed
                .submit(other.clone(), SessionMutation::Stop)
                .unwrap();
            let lost = driver().unwrap();
            assert_eq!(lost.id, *other);
            drop(lost);
            app.home.apply_session_feed_before_input();
            assert!(app.home.confirm_dialog.is_none());
            if activate {
                assert!(
                    matches!(app.home.handle_key(KeyEvent::from(KeyCode::Char('m')), None),
                    Some(Action::OpenStructuredView(id)) if id == *owner)
                );
                app.open_structured_view(owner).await.unwrap();
                assert_eq!(
                    app.home.structured_mount_activate.as_deref(),
                    Some(owner.as_str())
                );
                assert!(app.home.view_mode == crate::tui::home::ViewMode::Terminal);
                app.route_pasted_text("draft for composer").await;
            }
            app.home.apply_session_feed();
            if activate {
                assert!(app.home.confirm_dialog.is_none());
            } else {
                assert_eq!(
                    app.home.pending_indeterminate_resolution.as_deref(),
                    Some(other.as_str())
                );
            }
            assert!(tx.send(Ok(EmbeddedView::for_test(owner, None))).is_ok());
            assert!(app.poll_structured_mount());
            app.drain_structured_paste().await;
            let mounted = app.home.structured_preview.as_ref().unwrap();
            assert_eq!(mounted.is_active(), activate);
            if activate {
                assert_eq!(mounted.composer_text(), "draft for composer");
                app.home.apply_session_feed();
                assert!(app.home.confirm_dialog.is_none());
                app.home.structured_preview.as_mut().unwrap().deactivate();
                app.home.apply_session_feed();
                assert_eq!(
                    app.home.pending_indeterminate_resolution.as_deref(),
                    Some(other.as_str())
                );
            }
            assert!(!app.home.session_feed.can_submit(other));
        }
    }

    /// Fresh can still own the next input after an attempted mount did not
    /// install a view. An unrelated runtime confirmation must wait for Esc,
    /// but a Fresh owner on a different row does not block this row.
    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_input_without_a_preview_waits_before_runtime_confirmation() {
        use crate::daemon::SessionMutation;
        use crate::tui::home::tests::fixture_snapshot;
        use crate::tui::session_feed::SessionFeedResult;
        for keep_owner in [true, false] {
            let (mut app, _guard, ids) = app_on_two_structured_rows();
            let (owner, other) = (&ids[0], &ids[1]);
            let rows = app
                .home
                .instances()
                .map(crate::server::api::sessions::session_response_from_instance)
                .collect();
            let mut driver = app.home.session_feed.capture_request_driver_for_test();
            app.home
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(
                    fixture_snapshot(rows, "test", "test", 2),
                )));
            app.home.apply_session_feed();
            app.home.select_session_by_id(owner);
            let (_fresh_reply, receipt) = tokio::sync::oneshot::channel();
            app.home
                .fresh_restart_in_flight
                .insert(owner.clone(), (receipt, None));
            // The same continuation open_structured_view invokes after trying
            // to connect; Fresh may still be pending with no mounted preview.
            app.drain_pending_paste_for_structured_view(owner).await;
            assert!(app.home.structured_preview.is_none());
            assert!(app.home.structured_mount_activate.is_none());
            assert_eq!(
                app.pending_structured_owner().as_deref(),
                Some(owner.as_str())
            );
            app.route_pasted_text("submission for Fresh").await;
            assert!(app.hold_key_for_pending_structured_view(&KeyEvent::from(KeyCode::Enter)));
            app.route_pasted_text("later draft").await;

            if !keep_owner {
                app.home.select_session_by_id(other);
            }
            app.home
                .session_feed
                .submit(other.clone(), SessionMutation::Stop)
                .unwrap();
            let lost = driver().unwrap();
            assert_eq!(lost.id, *other);
            drop(lost);
            app.home.apply_session_feed_before_input();
            assert!(app.home.confirm_dialog.is_none());
            app.home.apply_session_feed();
            if keep_owner {
                assert!(
                    app.home.confirm_dialog.is_none(),
                    "Fresh owns the selected row even without a mounted preview"
                );
                let backend = crate::tui::hyperlink::HyperlinkBackend::new(
                    crate::tui::terminal_output::Output::default(),
                    Default::default(),
                );
                let mut terminal = Terminal::with_options(
                    backend,
                    ratatui::TerminalOptions {
                        viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(
                            0, 0, 100, 40,
                        )),
                    },
                )
                .unwrap();
                app.handle_key(KeyEvent::from(KeyCode::Esc), &mut terminal)
                    .await
                    .unwrap();
                assert!(app.pending_structured_owner().is_none());
                assert!(
                    app.home.confirm_dialog.is_none(),
                    "Esc does not promote an unseen modal"
                );
                app.home.apply_session_feed();
            }
            assert_eq!(
                app.home.pending_indeterminate_resolution.as_deref(),
                Some(other.as_str())
            );
            assert!(!app.home.session_feed.can_submit(other));
            let (completed, draft) = app
                .home
                .pending_paste_for_structured_view
                .remove(owner)
                .expect("Fresh keeps both input boundaries")
                .into_parts();
            assert_eq!(
                completed
                    .iter()
                    .map(|prompt| prompt.text.as_str())
                    .collect::<Vec<_>>(),
                ["submission for Fresh"]
            );
            assert_eq!(draft.text, "later draft");
            assert!(app.home.pending_paste.is_none());
            assert!(!app
                .home
                .pending_paste_for_structured_view
                .contains_key(other));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn another_rows_pending_mount_cannot_mask_the_selected_fresh_input() {
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        let (fresh, connecting) = (&ids[0], &ids[1]);
        let (_fresh_reply, receipt) = tokio::sync::oneshot::channel();
        app.home
            .fresh_restart_in_flight
            .insert(fresh.clone(), (receipt, None));
        app.drain_pending_paste_for_structured_view(fresh).await;
        app.route_pasted_text("Fresh draft").await;

        // A selection move and Enter on the other row can leave the old Fresh
        // drain waiting while the newly requested mount connects.
        app.home.selected_session = Some(connecting.clone());
        let (_mount_reply, mount) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((connecting.clone(), mount));
        app.open_structured_view(connecting).await.unwrap();
        app.route_pasted_text("other row draft").await;

        // The next sidebar click is applied before mount reconciliation.
        app.home.selected_session = Some(fresh.clone());
        assert_eq!(
            app.home.structured_mount_activate.as_deref(),
            Some(connecting.as_str())
        );
        assert_eq!(
            app.pending_structured_owner().as_deref(),
            Some(fresh.as_str()),
            "a stale mount must not mask a selected Fresh owner"
        );
        assert!(app.home.structured_mount_activate.is_none());
        app.route_pasted_text(" continued").await;
        assert_eq!(
            app.home.pending_paste_for_structured_view[fresh].text(),
            "Fresh draft continued"
        );
        assert_eq!(
            app.home.pending_paste_for_structured_view[connecting].text(),
            "other row draft"
        );
        assert!(app.home.pending_paste.is_none());
    }

    /// Text typed after Enter must not ride along on that submission: the Enter
    /// sends what preceded it, and the rest waits in the composer.
    #[tokio::test]
    #[serial_test::serial]
    async fn text_typed_after_enter_waits_in_the_composer() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();

        app.route_pasted_text("send this").await;
        assert!(app.hold_key_for_pending_structured_view(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        app.route_pasted_text(" not this").await;

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount Enter asked for is on screen");
        assert_eq!(
            view.submitted_prompts(),
            ["send this".to_string()],
            "only the text before Enter is submitted"
        );
        assert_eq!(
            view.composer_text(),
            "send this\n not this",
            "the refused prompt and the later text wait in the composer, whitespace intact"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
    }

    /// Two Enter presses while the mount connects are two submissions, not one
    /// draft with the boundary lost.
    #[tokio::test]
    #[serial_test::serial]
    async fn repeated_enter_presses_stay_separate_submissions() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();

        for (text, enter) in [("first", true), ("second", true)] {
            app.route_pasted_text(text).await;
            if enter {
                app.hold_key_for_pending_structured_view(&KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                ));
            }
        }

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        // The fake daemon refuses every send and puts the prompt back in the
        // composer. Replaying on that would paste "second" onto "first" and
        // submit both, so the refused prompt is the last one this mount sends.
        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount Enter asked for is on screen");
        assert_eq!(view.submitted_prompts(), ["first".to_string()]);
        assert_eq!(
            view.composer_text(),
            "first\nsecond",
            "the refused prompt and the one behind it wait in the composer"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));

        // Reopening the retained view has nothing buffered to replay.
        app.open_structured_view(&id).await.unwrap();
        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the retained view is still on screen");
        assert_eq!(view.submitted_prompts(), ["first".to_string()]);
        assert_eq!(view.composer_text(), "first\nsecond");
    }

    /// A click on the row's terminal takes the input from the row's structured view, whenever
    /// that view connects. What was typed for the view before the click stays there.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clicked_terminal_owns_the_input_whenever_the_structured_view_connects() {
        use crate::tui::home::tests::pane_focus::{held_text, terminal_receipt};
        use crate::tui::home::tests::{fixture_snapshot, live_send_state};
        use crate::tui::session_feed::SessionFeedResult;
        use crate::tui::structured_view::embedded::EmbeddedView;
        let cases = [
            "before the press",
            "while pressed",
            "before the pane",
            "after the pane",
        ];
        for connects in cases {
            let (mut app, _guard, id) = app_on_a_structured_row();
            app.home.mutate_instance(&id, |inst| {
                inst.auxiliary = vec![crate::session::AuxiliaryObservation {
                    target: crate::session::AuxiliaryTarget::Host { index: 0 },
                    pane: crate::session::PaneObservation {
                        state: crate::session::PanePresence::Alive,
                        tmux_session: Some("aoe_test_term".into()),
                        legacy_tool: None,
                    },
                }];
            });
            let session = crate::server::api::sessions::session_response_from_instance(
                app.home.get_instance(&id).unwrap(),
            );
            let publish = |app: &mut App, revision| {
                let snapshot = fixture_snapshot(vec![session.clone()], "test", "test", revision);
                let snapshot = SessionFeedResult::Snapshot(std::sync::Arc::new(snapshot));
                app.home.session_feed.publish_for_test(snapshot);
                app.home.apply_session_feed();
            };
            let mut sent = app.home.session_feed.capture_request_driver_for_test();
            publish(&mut app, 1);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut tx = Some(tx);
            app.structured_mount = Some((id.clone(), rx));
            app.open_structured_view(&id).await.unwrap();
            app.route_pasted_text("for the view").await;
            app.home.view_mode = crate::tui::home::ViewMode::Terminal;
            Terminal::new(ratatui::backend::TestBackend::new(120, 40))
                .unwrap()
                .draw(|frame| {
                    let theme = crate::tui::styles::Theme::default();
                    app.home.render(frame, frame.area(), &theme, None)
                })
                .unwrap();
            let outer = app.home.preview_outer_area;
            let (col, row) = (outer.x + outer.width / 2, outer.y + outer.height / 2);

            for now in cases {
                if now == "while pressed" {
                    assert!(!app.over_structured_view(col, row), "{connects}");
                    app.home.view_mode = crate::tui::home::ViewMode::Structured;
                    let mounted = app.home.structured_preview.is_some();
                    assert_eq!(app.over_structured_view(col, row), mounted, "{connects}");
                    app.home.view_mode = crate::tui::home::ViewMode::Terminal;
                    let press = MouseEventKind::Down(MouseButton::Left);
                    let tracked = app
                        .home
                        .track_pane_press(press, KeyModifiers::NONE, col, row);
                    assert!(tracked, "{connects}");
                } else if now == "before the pane" {
                    assert!(app.focus_pressed_pane(col, row), "{connects}");
                    app.route_pasted_text("for the terminal").await;
                } else if now == "after the pane" {
                    let epoch = "test".into();
                    let cursor = crate::daemon::RuntimeCursor { epoch, revision: 2 };
                    let receipt = terminal_receipt(&app.home, &id, 7);
                    sent().unwrap().prepared(cursor, receipt);
                    publish(&mut app, 2);
                    assert!(app.home.take_native_attachment().is_some(), "{connects}");
                    // Stands in for the worker that live mode starts.
                    let live = live_send_state(&id, "first", "aoe_test_term");
                    app.home.live_send = Some(live);
                }
                if now == connects {
                    let view = Ok(EmbeddedView::for_test(&id, None));
                    assert!(tx.take().unwrap().send(view).is_ok());
                    assert!(app.poll_structured_mount(), "{connects}");
                    app.drain_structured_paste().await;
                }
            }

            let view = app.home.structured_preview.as_ref().expect("mounted");
            assert!(!view.is_active(), "{connects}: it kept the screen");
            assert!(app.home.live_send.is_some(), "{connects}");
            let waiting = app.home.pending_paste_for_structured_view.get(&id);
            let draft = waiting.map_or_else(|| view.composer_text(), PendingStructuredInput::text);
            assert_eq!(draft, "for the view", "{connects}");
            assert_eq!(held_text(&mut app.home), "for the terminal", "{connects}");
        }
    }

    /// Esc while a mount connects gives up the hold without handing the text to
    /// Home, whose paste buffer feeds whichever row is selected next.
    #[tokio::test]
    #[serial_test::serial]
    async fn esc_leaves_the_held_text_with_its_own_row() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((ids[0].clone(), rx));
        app.open_structured_view(&ids[0]).await.unwrap();

        app.route_pasted_text("typed for the first row").await;
        assert!(!app.hold_key_for_pending_structured_view(&KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        )));

        assert!(
            app.home.pending_paste.is_none(),
            "Esc must not put one row's text in Home's paste buffer"
        );
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get(&ids[0])
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("typed for the first row"),
            "the text stays the first row's unsent draft"
        );

        // Selecting the other row and sending there drains the buffer that fed
        // Send Message; with nothing in it, the text cannot follow the reader.
        app.home.selected_session = Some(ids[1].clone());
        assert!(
            app.home.pending_paste.is_none(),
            "Send Message on the second row finds nothing to prefill"
        );

        // The first row still gets its text back when its mount lands.
        app.home.selected_session = Some(ids[0].clone());
        assert!(tx.send(Ok(EmbeddedView::for_test(&ids[0], None))).is_ok());
        assert!(app.poll_structured_mount());
        // Esc dropped the activation request, so the drain belongs to the next
        // Enter on this row, which replays the draft it kept.
        app.drain_pending_paste_for_structured_view(&ids[0]).await;
        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount is on screen");
        assert_eq!(view.composer_text(), "typed for the first row");
    }

    /// Backspace after a buffered Enter edits only the draft that has not been
    /// submitted: the frozen segment keeps its text, so no byte offset can ever
    /// land inside a multibyte character.
    #[tokio::test]
    #[serial_test::serial]
    async fn backspace_after_enter_leaves_the_frozen_segment_alone() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();

        let hold = |app: &mut App, code| {
            app.hold_key_for_pending_structured_view(&KeyEvent::new(code, KeyModifiers::NONE))
        };
        // Enter, then Backspace, then a multibyte character: with byte offsets
        // into one flat string the Backspace shifts the draft under the frozen
        // boundary and the replay slices inside 界.
        app.route_pasted_text("éa").await;
        hold(&mut app, KeyCode::Enter);
        hold(&mut app, KeyCode::Backspace);
        app.route_pasted_text("界").await;

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount Enter asked for is on screen");
        assert_eq!(
            view.submitted_prompts(),
            ["éa".to_string()],
            "the segment frozen by Enter is submitted whole"
        );
        assert_eq!(
            view.composer_text(),
            "éa\n界",
            "the refused segment and the multibyte draft both wait in the composer"
        );
    }

    /// An accepted segment leaves the submit lock held, so the segment after it
    /// waits. That wait belongs to this row's buffer alone: reopening after the
    /// lock clears must replay it once, never onto a copy the composer kept.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_held_segment_after_an_accepted_one_replays_once_on_reopen() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();
        for text in ["first", "second"] {
            app.route_pasted_text(text).await;
            assert!(app.hold_key_for_pending_structured_view(&KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )));
        }

        let mut view = EmbeddedView::for_test(&id, None);
        view.accept_submits_for_test(2);
        assert!(tx.send(Ok(view)).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount is on screen");
        assert_eq!(
            view.submitted_prompts(),
            ["first".to_string()],
            "the submit lock holds the second segment instead of sending it"
        );
        assert_eq!(
            view.composer_text(),
            "second",
            "the held segment waits in the composer, its only owner"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));

        // Reopening after the lock clears has nothing buffered, so the segment
        // is not submitted behind the reader's back.
        app.home
            .structured_preview
            .as_mut()
            .expect("mounted")
            .end_turn_for_test();
        app.drain_pending_paste_for_structured_view(&id).await;
        let view = app.home.structured_preview.as_ref().expect("mounted");
        assert_eq!(view.submitted_prompts(), ["first".to_string()]);
        assert_eq!(view.composer_text(), "second");
    }

    /// Text the reader typed after the last frozen segment is theirs: a replay
    /// must not paste onto it, and a blocked send must not take it away.
    #[tokio::test]
    #[serial_test::serial]
    async fn reader_text_in_the_composer_is_not_replayed_with_the_held_segment() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        app.home.structured_preview = Some(EmbeddedView::for_test(&id, None));
        app.home.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(vec!["frozen".into()], String::new()),
        );

        // The reader typed in the mounted composer, and the submit lock is held,
        // so the replay cannot send the frozen segment either.
        let view = app.home.structured_preview.as_mut().expect("mounted");
        view.paste_text_with_file_load("also do X").await;
        view.accept_submits_for_test(0);
        app.drain_pending_paste_for_structured_view(&id).await;

        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .expect("mounted")
                .submitted_prompts(),
            ["frozen".to_string()],
            "the segment goes out alone rather than merged with the reader's text"
        );
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .expect("mounted")
                .composer_text(),
            "frozen\nalso do X",
            "the reader's text follows the segment, on its own line"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
    }

    /// A landing mount for another row replaces the mounted preview; the
    /// outgoing composer text must survive as that row's draft.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_replacing_mount_parks_the_outgoing_previews_draft() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        app.home.structured_preview = Some(EmbeddedView::for_test(&ids[0], None));
        app.home
            .structured_preview
            .as_mut()
            .expect("mounted")
            .paste_text_with_file_load("unsent for the first row")
            .await;

        app.home.selected_session = Some(ids[1].clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((ids[1].clone(), rx));
        assert!(tx.send(Ok(EmbeddedView::for_test(&ids[1], None))).is_ok());
        assert!(app.poll_structured_mount());

        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .map(|view| view.session_id().to_owned()),
            Some(ids[1].clone())
        );
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get(&ids[0])
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("unsent for the first row")
        );
    }

    /// The held text is parked as the reader typed it: trimming would drop
    /// their leading indent and fuse it to the draft that follows.
    #[tokio::test]
    #[serial_test::serial]
    async fn parked_reader_text_keeps_its_whitespace() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        app.home.structured_preview = Some(EmbeddedView::for_test(&id, None));
        app.home.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(vec![], "  indented".into()),
        );
        app.home
            .structured_preview
            .as_mut()
            .expect("mounted")
            .paste_text_with_file_load("  held line\n")
            .await;

        app.drain_pending_paste_for_structured_view(&id).await;

        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .expect("mounted")
                .composer_text(),
            "  held line\n\n  indented",
            "both sides keep their whitespace and the draft stays after the held text"
        );
    }

    /// A pasted segment can open the composer's slash picker. The replay must
    /// submit it anyway: an Enter that accepts a completion leaves the segment
    /// in the buffer, so reopening would strand it and everything behind it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_segment_that_opens_a_picker_is_submitted_not_completed() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.open_structured_view(&id).await.unwrap();
        app.route_pasted_text("/compact").await;
        assert!(app.hold_key_for_pending_structured_view(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        app.route_pasted_text("then explain").await;

        let mut view = EmbeddedView::for_test(&id, None);
        view.offer_commands_for_test(&["compact", "clear"]);
        view.accept_submits_for_test(1);
        assert!(tx.send(Ok(view)).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        let view = app
            .home
            .structured_preview
            .as_ref()
            .expect("the mount is on screen");
        assert_eq!(
            view.submitted_prompts(),
            ["/compact".to_string()],
            "the frozen segment goes out as typed, not as an accepted completion"
        );
        assert_eq!(
            view.composer_text(),
            "then explain",
            "the input behind it is still in the composer, not stranded behind a picker"
        );
    }

    /// A refused segment sits in the composer, and leaving the row keeps it as
    /// the row's draft: returning shows it again without submitting it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_segment_survives_leaving_the_row() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((ids[0].clone(), rx));
        app.open_structured_view(&ids[0]).await.unwrap();
        app.route_pasted_text("  refused  ").await;
        assert!(app.hold_key_for_pending_structured_view(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        assert!(tx.send(Ok(EmbeddedView::for_test(&ids[0], None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .expect("mounted")
                .submitted_prompts(),
            ["refused".to_string()]
        );

        let view = app.home.structured_preview.as_ref().expect("mounted");
        assert_eq!(view.composer_text(), "refused");
        let first_id = view.retry_prompt_id_for_test().unwrap().to_owned();
        assert!(!app
            .home
            .pending_paste_for_structured_view
            .contains_key(&ids[0]));

        // The selection moves to the other row, which drops this preview.
        app.home.selected_session = Some(ids[1].clone());
        assert!(app.home.close_structured_preview());
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get(&ids[0])
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("refused"),
            "the refused prompt outlives the preview it failed in"
        );

        // Coming back shows it as a draft; nothing is submitted again.
        app.home.selected_session = Some(ids[0].clone());
        app.home.structured_preview = Some(EmbeddedView::for_test(&ids[0], None));
        app.drain_pending_paste_for_structured_view(&ids[0]).await;
        let view = app.home.structured_preview.as_mut().expect("mounted");
        assert!(view.submitted_prompts().is_empty());
        assert_eq!(view.composer_text(), "refused");
        assert_eq!(view.retry_prompt_id_for_test(), Some(first_id.as_str()));
        view.handle_event(crossterm::event::Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert_eq!(view.retry_prompt_id_for_test(), Some(first_id.as_str()));
        assert!(!app
            .home
            .pending_paste_for_structured_view
            .contains_key(&ids[0]));

        app.home.close_structured_preview();
        app.home
            .pending_paste_for_structured_view
            .get_mut(&ids[0])
            .unwrap()
            .submit();
        app.home.structured_preview = Some(EmbeddedView::for_test(&ids[0], None));
        app.drain_pending_paste_for_structured_view(&ids[0]).await;
        let view = app.home.structured_preview.as_ref().expect("mounted");
        assert_eq!(view.submitted_prompts(), ["refused"]);
        assert_eq!(view.retry_prompt_id_for_test(), Some(first_id.as_str()));
    }

    /// Text edited after a refusal is the reader's draft, not the refused
    /// segment: reopening must not submit it.
    #[tokio::test]
    #[serial_test::serial]
    async fn editing_a_refused_prompt_keeps_it_out_of_the_replay() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        use crossterm::event::Event;
        let (mut app, _guard, id) = app_on_a_structured_row();
        app.home.structured_preview = Some(EmbeddedView::for_test(&id, None));
        app.home.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(Vec::new(), " typed later".into()),
        );

        // The reader submits from the mounted composer and the daemon refuses,
        // restoring the prompt.
        let view = app.home.structured_preview.as_mut().expect("mounted");
        view.paste_text_with_file_load("refused").await;
        assert!(view.confirm_presentation(view.interaction_revision()));
        view.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert!(view.last_submit_rejected());
        // They edit it, then leave and reopen the row without pressing Enter.
        view.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('!'),
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert_eq!(view.composer_text(), "refused!");

        app.drain_pending_paste_for_structured_view(&id).await;

        let view = app.home.structured_preview.as_ref().expect("mounted");
        assert_eq!(
            view.submitted_prompts(),
            ["refused".to_string()],
            "the edit is a draft, so reopening submits nothing"
        );
        assert_eq!(
            view.composer_text(),
            "refused!\n typed later",
            "the edit stays in the composer, unchanged, with the text typed after its Enter"
        );
        assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
    }

    /// Whitespace-only edits to a refused prompt still make it a draft.
    #[tokio::test]
    #[serial_test::serial]
    async fn whitespace_edits_to_a_refused_prompt_keep_it_a_draft() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        use crossterm::event::Event;
        for (suffix, expected) in [(" ", "refused "), ("\n", "refused\n")] {
            let (mut app, _guard, id) = app_on_a_structured_row();
            app.home.structured_preview = Some(EmbeddedView::for_test(&id, None));
            let view = app.home.structured_preview.as_mut().expect("mounted");
            view.paste_text_with_file_load("refused").await;
            assert!(view.confirm_presentation(view.interaction_revision()));
            view.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )))
            .await
            .unwrap();
            assert!(view.last_submit_rejected());
            view.paste_text_with_file_load(suffix).await;
            assert_eq!(view.composer_text(), expected);

            app.home
                .pending_paste_for_structured_view
                .insert(id.clone(), PendingStructuredInput::default());
            app.drain_pending_paste_for_structured_view(&id).await;

            let view = app.home.structured_preview.as_ref().expect("mounted");
            assert_eq!(
                view.submitted_prompts(),
                ["refused".to_string()],
                "{suffix:?}: the edit is a draft, so reopening submits nothing more"
            );
            assert_eq!(view.composer_text(), expected, "{suffix:?}");
        }
    }

    /// A stopped replay leaves every unsent segment and the draft in the
    /// composer, in order, whitespace intact, with nothing past the stop sent.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_replay_shows_everything_unsent_in_the_composer() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        // Refused by the daemon, then held by the submit lock after an accept.
        for (accepted, sent) in [(0, Vec::<String>::new()), (1, vec!["first".to_string()])] {
            let (mut app, _guard, id) = app_on_a_structured_row();
            let mut view = EmbeddedView::for_test(&id, None);
            view.accept_submits_for_test(accepted);
            app.home.structured_preview = Some(view);
            let mut segments = vec!["blocked".to_string(), "later".to_string()];
            if accepted == 1 {
                segments.insert(0, "first".to_string());
            }
            app.home.pending_paste_for_structured_view.insert(
                id.clone(),
                PendingStructuredInput::from_parts(segments, "  draft \n".into()),
            );

            app.drain_pending_paste_for_structured_view(&id).await;

            let view = app.home.structured_preview.as_ref().expect("mounted");
            assert_eq!(view.submitted_prompts().len(), sent.len() + 1 - accepted);
            assert_eq!(&view.submitted_prompts()[..sent.len()], &sent[..]);
            assert_eq!(
                view.composer_text(),
                "blocked\nlater\n  draft \n",
                "accepted={accepted}"
            );
            assert!(!app.home.pending_paste_for_structured_view.contains_key(&id));
        }
    }

    /// A click can move the selection before the mount is reconciled, so the
    /// next paste must not still be buffered for the row the user left.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_paste_after_clicking_another_row_does_not_use_the_old_owner() {
        let (mut app, _guard, ids) = app_on_two_structured_rows();
        let (_tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((ids[0].clone(), rx));
        app.open_structured_view(&ids[0]).await.unwrap();
        assert_eq!(
            app.home.structured_mount_activate.as_deref(),
            Some(ids[0].as_str())
        );

        // The click lands before the event loop reconciles the mount target.
        app.home.selected_session = Some(ids[1].clone());
        app.route_pasted_text("pasted after the click").await;

        assert!(
            app.home.structured_mount_activate.is_none(),
            "the row Enter asked for no longer owns new input"
        );
        assert!(
            !app.home
                .pending_paste_for_structured_view
                .contains_key(&ids[0]),
            "the paste must not be buffered for the row the user left"
        );
        assert!(
            app.home.send_message_dialog.is_some()
                || app.home.pending_paste.as_deref() == Some("pasted after the click"),
            "the paste goes where Home's paste target is now"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn embedded_paste_burst_confirms_only_after_its_frame() {
        use crate::test_pty::{drain_terminal, private_terminal};
        use crate::tui::structured_view::embedded::EmbeddedView;
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, resume_terminal},
        };
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_output_guard, _) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        let mut emitted = Vec::new();
        let enter = KeyEvent::from(KeyCode::Enter);

        for (text, blocked, expected_draft, expected_sent) in [
            ("ok", false, "", &["ok"][..]),
            ("/com", false, "/compact ", &[][..]),
            ("held", true, "held", &[][..]),
        ] {
            let mut view = EmbeddedView::for_test(&id, None);
            view.offer_commands_for_test(&["compact"]);
            view.accept_submits_for_test(1);
            view.activate();
            app.home.structured_preview = Some(view);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                drain_terminal(&mut master, &mut emitted);
                app.draw(&mut terminal).unwrap();
                if app.home.presentation_ready {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
            }
            if blocked {
                block_terminal(&mut control);
            }
            let result = app
                .route_paste_burst(text, Some(enter), &mut terminal)
                .await;
            if blocked {
                resume_terminal(&control);
            }
            result.unwrap();
            if !blocked {
                // A writable PTY can still take more than one draw to present a frame.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while app.pending_burst_enter.is_some() {
                    assert!(std::time::Instant::now() < deadline, "{text}");
                    drain_terminal(&mut master, &mut emitted);
                    app.draw(&mut terminal).unwrap();
                    app.finish_burst_enter(&mut terminal).await.unwrap();
                }
            }
            let view = app.home.structured_preview.as_ref().unwrap();
            assert_eq!(view.submitted_prompts(), expected_sent, "{text}");
            assert_eq!(view.composer_text(), expected_draft, "{text}");
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !app.home.presentation_ready {
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
            assert!(std::time::Instant::now() < deadline);
        }
        app.finish_burst_enter(&mut terminal).await.unwrap();
        app.finish_burst_enter(&mut terminal).await.unwrap();
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .unwrap()
                .submitted_prompts(),
            ["held"]
        );

        for change in ["selection", "remount", "edit"] {
            let mut view = EmbeddedView::for_test(&id, None);
            view.accept_submits_for_test(1);
            view.activate();
            app.home.structured_preview = Some(view);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                drain_terminal(&mut master, &mut emitted);
                app.draw(&mut terminal).unwrap();
                if app.home.presentation_ready {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
            }
            block_terminal(&mut control);
            let result = app
                .route_paste_burst("old", Some(enter), &mut terminal)
                .await;
            resume_terminal(&control);
            result.unwrap();
            assert!(app.pending_burst_enter.is_some());
            match change {
                "remount" => {
                    let mut replacement = EmbeddedView::for_test(&id, None);
                    replacement.accept_submits_for_test(1);
                    replacement.activate();
                    replacement
                        .handle_event(Event::Paste("replacement draft".into()))
                        .await
                        .unwrap();
                    app.home.structured_preview = Some(replacement);
                }
                "edit" => {
                    app.home
                        .structured_preview
                        .as_mut()
                        .unwrap()
                        .handle_event(Event::Paste(" edit".into()))
                        .await
                        .unwrap();
                }
                _ => app.home.selected_session = None,
            }
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
            app.finish_burst_enter(&mut terminal).await.unwrap();
            assert!(app.pending_burst_enter.is_none());
            assert!(
                app.home
                    .structured_preview
                    .as_ref()
                    .is_none_or(|view| view.submitted_prompts().is_empty()),
                "{change}"
            );
            app.home.selected_session = Some(id.clone());
        }
    }

    /// A paste burst is replayed through the same owner check as a bracketed
    /// paste: while a mount connects, neither may fall through to Home.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_paste_burst_while_enter_connects_stays_with_the_requested_row() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));

        app.open_structured_view(&id).await.unwrap();
        app.route_pasted_text("pasted while connecting").await;

        assert!(
            app.home.pending_paste.is_none(),
            "a burst must not fall through to Home's paste target"
        );
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get(&id)
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("pasted while connecting")
        );

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        app.drain_structured_paste().await;

        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .map(|view| view.composer_text()),
            Some("pasted while connecting".to_owned()),
            "the burst reaches the view Enter opened"
        );
    }

    /// The daemon connection can drop while its row stays selected, and a
    /// completion from before the drop must not be installed on it.
    #[tokio::test]
    #[serial_test::serial]
    async fn losing_the_daemon_sidebar_drops_the_pending_mount() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.home.sidebar_source = crate::tui::session_feed::SidebarSource::Disconnected;

        app.reconcile_structured_preview();

        assert!(app.structured_mount.is_none(), "the mount is dropped");
        assert!(tx.is_closed(), "the connect sees its receiver go away");

        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount(), "the completion still redraws");
        assert!(
            app.home.structured_preview.is_none(),
            "a connect from before the drop is not installed"
        );
        assert_eq!(
            app.structured_mount_failed, None,
            "and its failure is not cached against the row"
        );
    }

    /// A connect that finishes after the user kept moving is dropped, not
    /// painted over the row they are on now.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_structured_mount_for_a_row_left_behind_is_dropped() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        app.home.selected_session = None;

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount(), "the placeholder clears");
        assert!(app.home.structured_preview.is_none());
    }

    /// A failed connect reports once and leaves the row on its "press Enter"
    /// page instead of retrying the socket on every tick.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_structured_mount_is_not_retried_while_selected() {
        let (mut app, _guard, id) = app_on_a_structured_row();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));
        assert!(tx.send(Err("ws connect failed".to_owned())).is_ok());

        assert!(app.poll_structured_mount(), "the error status is painted");
        assert_eq!(app.structured_mount_failed.as_deref(), Some(id.as_str()));
        assert!(app
            .update_status
            .as_ref()
            .is_some_and(|s| s.text.contains("ws connect failed")));
        assert!(
            !app.reconcile_structured_preview(),
            "a row that already failed is not remounted"
        );
        assert!(app.structured_mount.is_none());
        assert!(!app.home.structured_preview_pending);
    }

    /// Enter opens the same session while the preview connect is still running;
    /// that opened view owns the keyboard and must survive the late arrival.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_late_mount_does_not_replace_the_open_view() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        let mut opened = EmbeddedView::for_test(&id, None);
        opened.activate();
        app.home.structured_preview = Some(opened);
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(app.poll_structured_mount());
        assert!(
            app.home
                .structured_preview
                .as_ref()
                .is_some_and(|v| v.is_active()),
            "the view the user opened keeps the keyboard"
        );
    }

    /// Leaving a view the user typed into does not unmount it, so a duplicate
    /// connect landing afterwards must not take its draft away.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_late_mount_does_not_replace_a_view_the_user_left() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let (mut app, _guard, id) = app_on_a_structured_row();
        app.home.structured_preview = Some(EmbeddedView::for_test(&id, None));
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.structured_mount = Some((id.clone(), rx));

        assert!(tx.send(Ok(EmbeddedView::for_test(&id, None))).is_ok());
        assert!(
            app.poll_structured_mount(),
            "the pending placeholder clears"
        );
        assert!(
            app.home
                .structured_preview
                .as_ref()
                .is_some_and(|v| v.session_id() == id),
            "the mounted view is kept rather than rebuilt underneath the user"
        );
    }

    fn key_app() -> (App, Terminal<TuiBackend>) {
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        // No test reaches a real Daemon; a dismissal stays unanswered unless a test answers it.
        hold_dismiss_requests(&mut app);
        let backend = crate::tui::hyperlink::HyperlinkBackend::new(
            crate::tui::terminal_output::Output::default(),
            Default::default(),
        );
        let terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 40)),
            },
        )
        .unwrap();
        (app, terminal)
    }

    fn app_update() -> UpdateInfo {
        UpdateInfo {
            available: true,
            current_version: "1.0.0".into(),
            latest_version: "1.1.0".into(),
        }
    }

    fn image_update() -> ImageUpdate {
        ImageUpdate {
            image: "ghcr.io/agent-of-empires/aoe-sandbox:latest".into(),
            remote_digest: "sha256:abc".into(),
        }
    }

    const CTRL_X: KeyEvent = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

    /// Delivers `report` as the answer to a pull `request` in flight.
    fn answer_pull(app: &mut App, request: PullRequest, answer: impl Into<PullAnswer>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.pull_rx = Some((request, rx));
        tx.send(answer.into()).unwrap();
        app.poll_pull();
    }

    /// One frame, as the event loop draws before each key; returns the screen text.
    fn draw(app: &mut App) -> String {
        draw_at(app, 100)
    }

    fn draw_at(app: &mut App, width: u16) -> String {
        let mut screen = Terminal::new(ratatui::backend::TestBackend::new(width, 30)).unwrap();
        screen
            .draw(|frame| app.drawn_bar = app.render(frame))
            .unwrap();
        screen
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn dismiss_does_not_act_on_a_buffered_update_bar() {
        use crate::test_pty::{drain_terminal, private_terminal};
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, resume_terminal},
        };
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let (mut app, _) = key_app();
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_output_guard, _) = install_test_output(slave);
        let mut terminal = output_test_terminal();
        let mut emitted = Vec::new();
        app.update_info = Some(app_update());
        app.update_status = Some(UpdateStatus::persistent("visible status".into()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            app.draw(&mut terminal).unwrap();
            drain_terminal(&mut master, &mut emitted);
            if matches!(app.drawn_bar, Some(DrawnBar::Status(_))) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }

        app.update_status.as_mut().unwrap().expires_at = Some(std::time::Instant::now());
        block_terminal(&mut control);
        app.draw(&mut terminal).unwrap();
        assert!(app.pending_presentation.is_some());
        assert!(app.admit_terminal_handoff().unwrap().is_none());
        assert!(app.pending_presentation.is_some());
        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert_eq!(app.update_info, Some(app_update()));
        assert_eq!(app.dismissed_update_version, None);

        resume_terminal(&control);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            drain_terminal(&mut master, &mut emitted);
            app.draw(&mut terminal).unwrap();
            if matches!(app.drawn_bar, Some(DrawnBar::AppUpdate { .. })) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert!(app.update_info.is_none());
        assert_eq!(app.dismissed_update_version.as_deref(), Some("1.1.0"));
    }

    /// With a Daemon, the update on the bar is the one its image-status offers. A poll that no
    /// longer offers it (dismissed or pulled from the web) takes it off, and an answer that says
    /// nothing, as without a Daemon, keeps it. After a watched pull is Done, a poll still
    /// offering the update it installed doesn't bring it back, but a newer one shows.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_daemon_poll_sets_the_image_update_on_the_bar() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let (mut app, _terminal) = key_app();
        let answer = |pull, offer| PullAnswer {
            report: PullReport::State(pull),
            offer: Some(offer),
            image: None,
            flight: None,
            outcome_flight: None,
            pull_command: None,
        };
        let offered =
            |update: &ImageUpdate| answer(PullState::Idle, ImageOffer::Update(update.clone()));
        let newer = ImageUpdate {
            remote_digest: "sha256:def".into(),
            ..image_update()
        };

        answer_pull(&mut app, PullRequest::Poll, offered(&image_update()));
        assert_eq!(app.image_update, Some(image_update()), "a poll offers it");
        draw(&mut app);
        assert!(matches!(app.drawn_bar, Some(DrawnBar::ImageUpdate { .. })));
        answer_pull(
            &mut app,
            PullRequest::Poll,
            PullReport::State(PullState::Idle),
        );
        assert_eq!(
            app.image_update,
            Some(image_update()),
            "an answer without an offer keeps it"
        );
        answer_pull(
            &mut app,
            PullRequest::Poll,
            answer(PullState::Idle, ImageOffer::NoUpdate),
        );
        assert_eq!(app.image_update, None, "no longer offered");

        app.dismissed_image_digest = Some(image_update().remote_digest);
        answer_pull(&mut app, PullRequest::Poll, offered(&image_update()));
        assert_eq!(
            app.image_update, None,
            "dismissed here before the Daemon read it"
        );
        app.dismissed_image_digest = None;

        answer_pull(&mut app, PullRequest::Poll, offered(&image_update()));
        app.pull_image = image_update().image;
        app.pull.start();
        answer_pull(
            &mut app,
            PullRequest::Poll,
            answer(
                PullState::Done {
                    digest: Some(image_update().remote_digest),
                },
                ImageOffer::Update(image_update()),
            ),
        );
        assert_eq!(app.pull.line(), Some(&PullLine::Done));
        assert_eq!(app.image_update, None, "the update just pulled came back");
        answer_pull(&mut app, PullRequest::Poll, offered(&newer));
        assert_eq!(app.image_update, Some(newer), "a newer update shows");
    }

    /// #5747: each Ctrl+X acts on the line on screen, never one hidden behind it.
    #[tokio::test]
    #[serial_test::serial]
    async fn dismiss_during_a_pull_hides_only_the_pull_line() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let (mut app, mut terminal) = key_app();
        app.update_info = Some(app_update());
        app.image_update = Some(image_update());
        app.pull_image = image_update().image;
        app.pull.start();
        let dismissed = || AppStateConfig::load().unwrap().dismissed_update_version;

        draw(&mut app);
        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert!(app.pull.line().is_none(), "the pull line stays on screen");
        assert!(
            app.pull.hidden_progress().is_some(),
            "the hidden pull lost its progress"
        );
        assert_eq!(app.update_info, Some(app_update()));
        assert_eq!(app.dismissed_update_version, None);
        assert_eq!(dismissed(), None);

        answer_pull(
            &mut app,
            PullRequest::Poll,
            PullReport::State(PullState::Done {
                digest: Some(image_update().remote_digest),
            }),
        );
        assert_eq!(app.pull.line(), Some(&PullLine::Done));
        assert_eq!(
            app.image_update, None,
            "a finished pull still offers the image"
        );

        draw(&mut app);
        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert!(app.pull.line().is_none());
        assert_eq!(app.update_info, Some(app_update()));

        draw(&mut app);
        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert!(app.update_info.is_none());
        assert_eq!(dismissed(), Some("1.1.0".into()));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_key_the_update_bar_takes_ends_the_pointer_preview() {
        let (mut app, _guard, _) = app_on_two_structured_rows();
        let (_, mut terminal) = key_app();
        hold_dismiss_requests(&mut app);
        app.update_info = Some(app_update());
        draw(&mut app);
        let rested = (0..30).any(|row| {
            app.home.handle_hover(3, row);
            app.home
                .tick_hover_preview(std::time::Instant::now() + Duration::from_secs(1))
        });
        assert!(rested);
        let shown = draw(&mut app);
        assert!(shown.contains("pointer preview"), "{shown}");

        app.handle_key(CTRL_X, &mut terminal).await.unwrap();
        assert!(app.update_info.is_none(), "the bar took the key");
        assert!(!draw(&mut app).contains("pointer preview"));
    }

    /// Records each pull request instead of sending it.
    fn record_pull_requests(app: &mut App) -> std::sync::Arc<std::sync::Mutex<Vec<PullRequest>>> {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent = log.clone();
        app.pull_runner = Box::new(move |request, _, _| {
            sent.lock().unwrap().push(request);
            tokio::sync::oneshot::channel().1
        });
        log
    }

    type SentPulls = std::sync::Arc<
        std::sync::Mutex<
            Vec<(
                PullRequest,
                String,
                tokio::sync::oneshot::Sender<PullAnswer>,
            )>,
        >,
    >;

    /// Keeps each pull request, its image and the sender that answers it.
    fn hold_pull_requests(app: &mut App) -> SentPulls {
        let log = SentPulls::default();
        let sent = log.clone();
        app.pull_runner = Box::new(move |request, image, _| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            sent.lock().unwrap().push((request, image, tx));
            rx
        });
        log
    }

    type SentDismissals =
        std::sync::Arc<std::sync::Mutex<Vec<(String, tokio::sync::oneshot::Sender<bool>)>>>;

    /// Holds each dismissal the App sends, so a test answers whether the Daemon saved it.
    fn hold_dismiss_requests(app: &mut App) -> SentDismissals {
        let log = SentDismissals::default();
        let sent = log.clone();
        app.dismiss_runner = Box::new(move |digest| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            sent.lock().unwrap().push((digest, tx));
            rx
        });
        log
    }

    fn sent_requests(sent: &SentPulls) -> Vec<(PullRequest, String)> {
        sent.lock()
            .unwrap()
            .iter()
            .map(|(request, image, _)| (*request, image.clone()))
            .collect()
    }

    /// Answers the `index`th request sent, then reads the answer as the event loop does.
    /// Returns whether the bar asked for a repaint.
    fn answer_sent(
        app: &mut App,
        sent: &SentPulls,
        index: usize,
        answer: impl Into<PullAnswer>,
    ) -> bool {
        let (request, _, tx) = sent.lock().unwrap().remove(index);
        tx.send(answer.into())
            .expect("pull answer receiver is live");
        assert_eq!(app.pull_rx.as_ref().map(|(r, _)| *r), Some(request));
        app.poll_pull()
    }

    /// A cancel names the pull shown. A poll finding another pull ends the prompt, so a `y`
    /// then cancels nothing; and if the pull is replaced after the cancel went out, the
    /// Daemon's refusal leaves the line and says nothing was cancelled.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancel_names_the_pull_shown_and_not_one_that_replaced_it() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        const IMAGE: &str = "ghcr.io/example/watched:latest";
        let (mut app, mut terminal) = key_app();
        type Sent = Vec<(
            PullRequest,
            Option<u64>,
            tokio::sync::oneshot::Sender<PullAnswer>,
        )>;
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Sent::new()));
        let log = sent.clone();
        app.pull_runner = Box::new(move |request, _, flight| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            log.lock().unwrap().push((request, flight, tx));
            rx
        });
        let answer = |app: &mut App, report: PullReport, flight: Option<u64>| {
            let (_, _, tx) = sent.lock().unwrap().remove(0);
            tx.send(PullAnswer {
                flight,
                ..report.into()
            })
            .expect("pull answer receiver is live");
            app.poll_pull()
        };
        let requests = || {
            sent.lock()
                .unwrap()
                .iter()
                .map(|(request, flight, _)| (*request, *flight))
                .collect::<Vec<_>>()
        };
        let ctrl_e = bindings::key_event(bindings::ActionId::CancelImagePull, false).unwrap();
        let confirm = KeyEvent::new(CONFIRM_CANCEL_PULL, KeyModifiers::NONE);
        let running = || PullReport::State(PullState::Running(Default::default()));

        app.start_pull(IMAGE.into());
        answer(&mut app, running(), Some(1));
        app.handle_key(ctrl_e, &mut terminal).await.unwrap();
        app.schedule_pull_poll(app.next_pull_poll);
        assert!(
            answer(&mut app, running(), Some(2)),
            "the ended prompt asked for no repaint"
        );
        app.handle_key(confirm, &mut terminal).await.unwrap();
        assert!(
            requests().is_empty(),
            "y cancelled the pull that replaced it"
        );
        assert!(app.pull.running());

        app.handle_key(ctrl_e, &mut terminal).await.unwrap();
        app.handle_key(confirm, &mut terminal).await.unwrap();
        assert_eq!(requests(), [(PullRequest::Cancel, Some(2))]);
        assert!(answer(&mut app, PullReport::Replaced, None));
        assert!(app.pull.running(), "a refused cancel cleared the line");
        assert_eq!(
            app.update_status.as_ref().map(|s| s.text.as_str()),
            Some(image_pull::CANCEL_REPLACED)
        );
    }

    /// A pull records what the Daemon's Done says it installed, never an offer: not one seen
    /// after it was first seen with nothing on offer, not one for a tag that moved before this
    /// TUI saw the pull, and not another image's. A Done with no digest records nothing and
    /// hides no offer. The pull waiting behind an outcome records its own Done the same way.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pull_records_the_install_its_done_reports() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let a = image_update();
        let at = |digest: &str| ImageUpdate {
            image: a.image.clone(),
            remote_digest: digest.into(),
        };
        let (d1, d2, d3) = (at("sha256:d1"), at("sha256:d2"), at("sha256:d3"));
        let b = ImageUpdate {
            image: "ghcr.io/example/other:latest".into(),
            remote_digest: "sha256:bbb".into(),
        };
        let b_at_d1 = ImageUpdate {
            image: b.image.clone(),
            remote_digest: d1.remote_digest.clone(),
        };
        enum Step<'a> {
            /// This TUI starts a pull of A, and the Daemon answers that it runs.
            Start,
            /// A poll shows A's pull running, with this offer (None: nothing on offer).
            Run(Option<&'a ImageUpdate>),
            /// A poll shows A's pull failed, with nothing on offer.
            Fail,
            /// Ctrl+X on the drawn outcome: a pull waiting behind it takes the line.
            Ack,
            /// A poll shows A's pull done, with the digest the Daemon reports and this offer.
            Done(Option<&'a str>, Option<&'a ImageUpdate>),
        }
        use Step::{Ack, Done, Fail, Run, Start};
        // (case, on offer first, steps, recorded install, offer after, label)
        type Case<'a> = (
            &'a str,
            Option<&'a ImageUpdate>,
            Vec<Step<'a>>,
            Option<&'a ImageUpdate>,
            Option<&'a ImageUpdate>,
            &'a str,
        );
        let cases: [Case; 8] = [
            (
                "started here",
                Some(&d1),
                vec![Start, Done(Some("sha256:d1"), Some(&d1))],
                Some(&d1),
                None,
                "the pull's own install stayed on offer",
            ),
            (
                "seen with no offer, then offered D2",
                None,
                vec![
                    Run(None),
                    Run(Some(&d2)),
                    Done(Some("sha256:d1"), Some(&d2)),
                ],
                Some(&d1),
                Some(&d2),
                "a pull seen with no offer recorded a later offer, not what it installed",
            ),
            (
                "the tag moved before first sight",
                Some(&d2),
                vec![Run(Some(&d2)), Done(Some("sha256:d1"), Some(&d2))],
                Some(&d1),
                Some(&d2),
                "a tag that moved before first sight was recorded as installed",
            ),
            (
                "no digest",
                Some(&d1),
                vec![Start, Done(None, Some(&d1))],
                None,
                Some(&d1),
                "a Done with no digest hid an offer",
            ),
            (
                "waiting behind an outcome",
                Some(&d1),
                vec![
                    Start,
                    Done(Some("sha256:d1"), None),
                    Run(Some(&d2)),
                    Done(Some("sha256:d2"), Some(&d3)),
                    Ack,
                ],
                Some(&d2),
                Some(&d3),
                "the pull behind an outcome recorded the wrong install",
            ),
            (
                "promoted from behind a failure",
                Some(&d1),
                vec![
                    Start,
                    Fail,
                    Run(Some(&d2)),
                    Ack,
                    Run(Some(&d3)),
                    Done(Some("sha256:d2"), Some(&d3)),
                ],
                Some(&d2),
                Some(&d3),
                "a promoted pull recorded an offer, not its install",
            ),
            (
                "another image on offer",
                Some(&b),
                vec![Start, Done(Some("sha256:d1"), Some(&b))],
                Some(&d1),
                Some(&b),
                "A's pull took off B",
            ),
            (
                "another image at the installed digest",
                Some(&d1),
                vec![Start, Done(Some("sha256:d1"), Some(&b_at_d1))],
                Some(&d1),
                Some(&b_at_d1),
                "an offer of B at A's digest was suppressed",
            ),
        ];
        for (case, offered, steps, installed, after, label) in cases {
            let (mut app, _terminal) = key_app();
            let sent = hold_pull_requests(&mut app);
            app.image_update = offered.cloned();
            for step in steps {
                let (report, offer) = match step {
                    Start => {
                        app.start_pull(a.image.clone());
                        answer_sent(
                            &mut app,
                            &sent,
                            0,
                            PullReport::State(PullState::Running(Default::default())),
                        );
                        continue;
                    }
                    Ack => {
                        assert!(
                            app.pull.dismiss(&app.pull.drawn().unwrap()),
                            "{case}: Ctrl+X on the outcome"
                        );
                        continue;
                    }
                    Run(offer) => (PullState::Running(Default::default()), offer),
                    Fail => (
                        PullState::Failed {
                            reason: crate::containers::image_pull::PullFailureReason::Network,
                            message: String::new(),
                            error: String::new(),
                        },
                        None,
                    ),
                    Done(digest, offer) => (
                        PullState::Done {
                            digest: digest.map(str::to_string),
                        },
                        offer,
                    ),
                };
                answer_pull(
                    &mut app,
                    PullRequest::Poll,
                    PullAnswer {
                        report: PullReport::State(report),
                        offer: Some(
                            offer
                                .cloned()
                                .map_or(ImageOffer::NoUpdate, ImageOffer::Update),
                        ),
                        image: Some(a.image.clone()),
                        flight: None,
                        outcome_flight: None,
                        pull_command: None,
                    },
                );
            }
            assert_eq!(app.pulled_image.as_ref(), installed, "{case}: {label}");
            assert_eq!(app.image_update.as_ref(), after, "{case}: the offer");
        }

        // The offer moves to B between opening A's confirm and pressing `y`: the Start is A's.
        let (mut app, mut terminal) = key_app();
        let sent = hold_pull_requests(&mut app);
        app.image_update = Some(a.clone());
        app.home.prompt_pull_sandbox_image(a.image.clone());
        draw(&mut app);
        let painted = app.home.painted_confirmation;
        assert!(painted.is_some());
        app.home.acknowledge_confirmation(painted);
        app.image_update = Some(b.clone());
        let yes = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        app.handle_key(yes, &mut terminal).await.unwrap();
        assert_eq!(
            sent_requests(&sent),
            [(PullRequest::Start, a.image.clone())]
        );

        // Another client's pull that started and finished between two polls is first seen at
        // Done. Nothing here watched it, so it shows nothing and records no install; the Daemon's
        // next status, read after the pull dropped its cached check, takes the offer off.
        let (mut app, _terminal) = key_app();
        app.image_update = Some(a.clone());
        let seen = |offer| PullAnswer {
            report: PullReport::State(PullState::Done {
                digest: Some(a.remote_digest.clone()),
            }),
            offer: Some(offer),
            image: Some(a.image.clone()),
            flight: Some(5),
            outcome_flight: None,
            pull_command: None,
        };
        answer_pull(
            &mut app,
            PullRequest::Poll,
            seen(ImageOffer::Update(a.clone())),
        );
        assert_eq!(app.pull.line(), None, "a pull first seen at Done was shown");
        assert_eq!(
            app.pulled_image, None,
            "a pull first seen at Done recorded an install"
        );
        answer_pull(&mut app, PullRequest::Poll, seen(ImageOffer::NoUpdate));
        assert_eq!(
            app.image_update, None,
            "a pull first seen at Done: the offer"
        );
    }

    /// One trashed row, selected, for its retained reader.
    fn retained_app() -> (App, crate::session::test_support::AppDirGuard, String) {
        let guard = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut inst = crate::session::Instance::new("retained", "/tmp");
        inst.trash();
        inst.source_profile = "test".into();
        crate::session::Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![inst.clone()];
                Ok(())
            })
            .unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&["claude"]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.home.selected_session = Some(inst.id.clone());
        (app, guard, inst.id)
    }

    /// A key a retained reader, an embedded view, or a view still mounting takes ends the cancel
    /// prompt as any key does, so a `y` after it doesn't cancel, and acknowledges a drawn Done.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_key_routed_past_the_pull_ends_its_cancel_prompt() {
        use crate::tui::structured_view::embedded::EmbeddedView;
        let ctrl_e = bindings::key_event(bindings::ActionId::CancelImagePull, false).unwrap();
        let confirm = KeyEvent::new(CONFIRM_CANCEL_PULL, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let typed = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let paths = ["retained reader", "embedded view", "mounting view"];
        // The cancel prompt, a Done line on screen, and one not drawn yet, which stays.
        for (path, case) in paths
            .into_iter()
            .flat_map(|path| ["prompt", "drawn done", "undrawn done"].map(|case| (path, case)))
        {
            let (mut app, _guard, id) = if path == "retained reader" {
                retained_app()
            } else {
                app_on_a_structured_row()
            };
            let (_, mut terminal) = key_app();
            let sent = record_pull_requests(&mut app);
            app.pull.start();
            app.pull.note_flight(Some(1));
            if case == "prompt" {
                app.handle_key(ctrl_e, &mut terminal).await.unwrap();
                assert!(app.pull.cancel_prompt(std::time::Instant::now()), "{path}");
            } else {
                app.pull.apply(
                    PullRequest::Poll,
                    PullReport::State(PullState::Done { digest: None }),
                );
                if case == "drawn done" {
                    app.drawn_bar = app.pull.drawn().map(DrawnBar::Pull);
                }
            }
            match path {
                "retained reader" => {
                    let generation = app.home.get_instance(&id).unwrap().lifecycle_generation;
                    app.home.retained_focus = Some((id.clone(), generation));
                    assert!(app.home.retained_reader_focused(), "{path}");
                    app.handle_key(esc, &mut terminal).await.unwrap();
                    assert!(!app.home.retained_reader_focused(), "{path}: Esc closes it");
                }
                "embedded view" => {
                    let mut view = EmbeddedView::for_test(&id, None);
                    view.activate();
                    app.home.structured_preview = Some(view);
                    app.handle_key(typed, &mut terminal).await.unwrap();
                    app.home.structured_preview = None;
                }
                _ => {
                    app.home.structured_mount_activate = Some(id.clone());
                    app.handle_key(typed, &mut terminal).await.unwrap();
                    assert!(
                        app.home.pending_paste_for_structured_view.contains_key(&id),
                        "{path}: the key was held"
                    );
                    app.home.structured_mount_activate = None;
                }
            }
            match case {
                "prompt" => {
                    assert!(!app.pull.cancel_prompt(std::time::Instant::now()), "{path}");
                    app.handle_key(confirm, &mut terminal).await.unwrap();
                    assert!(sent.lock().unwrap().is_empty(), "{path}: y cancelled");
                }
                "drawn done" => assert_eq!(app.pull.line(), None, "{path}: Done stayed"),
                _ => assert_eq!(app.pull.line(), Some(&PullLine::Done), "{path}"),
            }
        }
    }

    /// The store-move line has nothing to dismiss: Ctrl+X and the pull key leave the image
    /// update behind it alone.
    /// Ctrl+X hides the update for the session and asks the TUI's Daemon to keep the dismissal.
    /// The TUI never writes or reads this machine's copy: with a remote Daemon it isn't that
    /// Daemon's, and the Daemon's offer already leaves out what it dismissed.
    #[tokio::test]
    #[serial_test::serial]
    async fn image_dismissal_goes_to_the_daemon() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let update = image_update();
        let offer = || ImageOffer::Update(image_update());

        // This machine's record of a dismissal doesn't hide a Daemon's offer.
        update_app_state(|s| s.dismissed_image_digest = Some(update.remote_digest.clone()))
            .unwrap();
        let (mut app, _terminal) = key_app();
        assert!(
            app.offer_image_update(offer()),
            "hidden by this machine's app_state"
        );
        update_app_state(|s| s.dismissed_image_digest = None).unwrap();

        // Not saved: `PullSource::dismiss` answers false for a refusal and a transport error alike.
        for (label, answer) in [
            ("saved", Some(true)),
            ("not saved", Some(false)),
            ("runner gone", None),
        ] {
            let (mut app, mut terminal) = key_app();
            let sent = hold_dismiss_requests(&mut app);
            assert!(app.offer_image_update(offer()), "{label}");
            draw(&mut app);
            app.handle_key(CTRL_X, &mut terminal).await.unwrap();
            assert_eq!(app.image_update, None, "{label}: not hidden at once");
            let (digest, tx) = {
                let mut sent = sent.lock().unwrap();
                assert_eq!(sent.len(), 1, "{label}: dismissals sent");
                sent.remove(0)
            };
            assert_eq!(digest, update.remote_digest, "{label}");
            match answer {
                Some(saved) => tx.send(saved).unwrap(),
                None => drop(tx),
            }
            let saved = answer == Some(true);
            assert_eq!(app.poll_image_dismiss(), !saved, "{label}: redraw");
            assert_eq!(
                app.update_status.as_ref().map(|s| s.text.as_str()),
                (!saved).then_some(DISMISS_UNSAVED),
                "{label}"
            );
            assert!(
                !app.offer_image_update(offer()),
                "{label}: offered again this session"
            );
            assert_eq!(
                AppStateConfig::load().unwrap().dismissed_image_digest,
                None,
                "{label}: the TUI wrote app_state itself"
            );
        }
    }

    /// A terminal too small for the update bar's row shows no line, so its keys have nothing
    /// to act on.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_terminal_too_small_for_the_update_bar_records_no_line() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let (mut app, _terminal) = key_app();
        app.image_update = Some(image_update());
        for (width, height) in [(100, 1), (100, 0), (0, 30)] {
            let mut screen =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            screen
                .draw(|frame| app.drawn_bar = app.render(frame))
                .unwrap();
            assert_eq!(app.drawn_bar, None, "{width}x{height}");
        }
        draw(&mut app);
        assert!(app.drawn_bar.is_some(), "a full-size frame draws the bar");
    }

    /// The pull key is the registry's Update chord: bare `u`, or Ctrl+U under strict hotkeys.
    #[tokio::test]
    #[serial_test::serial]
    async fn image_pull_key_follows_strict_hotkeys() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let bare_u = KeyEvent::from(KeyCode::Char('u'));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        for (strict, key, opens) in [
            (false, bare_u, true),
            (true, bare_u, false),
            (true, ctrl_u, true),
        ] {
            let (mut app, mut terminal) = key_app();
            app.home.strict_hotkeys = strict;
            app.image_update = Some(image_update());
            draw(&mut app);
            app.handle_key(key, &mut terminal).await.unwrap();
            assert_eq!(
                app.home.confirm_dialog.is_some(),
                opens,
                "strict={strict} key={key:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn startup_onboarding_preserves_saved_state_during_config_edits() {
        for readable_state in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::session::get_profile_dir("test").unwrap();
            update_app_state(|state| {
                state.has_seen_welcome = true;
                state.has_responded_to_telemetry = true;
                state.last_seen_version = Some(env!("CARGO_PKG_VERSION").to_string());
            })
            .unwrap();
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                false,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            let state_path = crate::session::config::state_path().unwrap();
            let saved = if readable_state {
                format!(
                    "{}\n# preserve this state file\n",
                    std::fs::read_to_string(&state_path).unwrap()
                )
            } else {
                "[state\n".to_string()
            };
            std::fs::write(&state_path, &saved).unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.available_tools_rx = Some(rx);
            assert!(!app.poll_tool_detection(), "detection is still pending");

            std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();
            assert!(Config::load().is_err());
            let saved_state = AppStateConfig::load();
            assert_eq!(saved_state.is_ok(), readable_state);
            if let Ok(state) = saved_state {
                assert!(state.has_seen_welcome);
            }
            tx.send(DetectedTools {
                tools: AvailableTools::with_tools(&["claude"]),
            })
            .unwrap();
            assert!(app.poll_tool_detection());

            assert!(
                !app.home.has_dialog(),
                "a malformed global config must not onboard an initialized user"
            );
            assert_eq!(
                std::fs::read_to_string(state_path).unwrap(),
                saved,
                "no spurious onboarding write may rewrite saved state"
            );
            assert!(!app.poll_tool_detection(), "startup completes only once");
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    #[serial_test::serial]
    async fn startup_detection_shutdown_reaps_an_in_flight_probe() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::get_profile_dir("test").unwrap();
        let _memo = crate::tmux::AgentAvailabilityGuard::capture();
        crate::tmux::invalidate_agent_availability();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gate = temp.path().join("gate");
        nix::unistd::mkfifo(
            &gate,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let pid_file = temp.path().join("probe-pid");
        let probe = bin.join("vibe");
        std::fs::write(
            &probe,
            format!(
                "#!/bin/sh\necho $$ > {}\nread gate < {}\n",
                shell_words::quote(pid_file.to_str().unwrap()),
                shell_words::quote(gate.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::EnvGuard::set(&[(
            "PATH",
            format!("{}:/usr/bin:/bin", bin.display()),
        )]);
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&["claude"]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.spawn_tool_detection(false);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Ok(value) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = value.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "probe did not reach its gate"
            );
            std::thread::yield_now();
        };
        app.home.show_no_agents();
        assert_eq!(
            app.home
                .handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), None),
            Some(Action::RecheckAgents)
        );
        let worker_id = app
            .tool_detection
            .as_ref()
            .unwrap()
            .thread
            .as_ref()
            .unwrap()
            .thread()
            .id();
        app.spawn_tool_detection(true);
        assert_eq!(
            app.tool_detection
                .as_ref()
                .unwrap()
                .thread
                .as_ref()
                .unwrap()
                .thread()
                .id(),
            worker_id
        );
        app.tool_detection = None;
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn startup_declares_no_agents_only_when_structured_view_is_off() {
        for tools in [&[][..], &["claude"][..]] {
            let temp = tempfile::tempdir().unwrap();
            let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::session::get_profile_dir("test").unwrap();
            crate::session::config::update_config(|config| {
                config.acp.structured_view = crate::session::config::StructuredView::Off;
            })
            .unwrap();
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                false,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.available_tools_rx = Some(rx);
            tx.send(DetectedTools {
                tools: AvailableTools::with_tools(tools),
            })
            .unwrap();
            assert!(app.poll_tool_detection());
            assert_eq!(
                app.home.no_agents_dialog.is_some(),
                tools.is_empty(),
                "{tools:?}"
            );
            // The dead-end screen and the welcome never share the first run.
            assert_eq!(app.home.welcome_dialog.is_none(), tools.is_empty());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn startup_asks_about_usage_counts_on_a_line_until_answered_unless_do_not_track() {
        // (answered, DO_NOT_TRACK, upgraded, asks)
        for (answered, dnt, upgraded, asks) in [
            (false, false, false, true),
            (false, false, true, true),
            (true, false, false, false),
            (false, true, false, false),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let _env = if dnt {
                crate::session::test_support::EnvGuard::set(&[("DO_NOT_TRACK", "1")])
            } else {
                crate::session::test_support::EnvGuard::unset(&["DO_NOT_TRACK"])
            };
            crate::session::get_profile_dir("test").unwrap();
            update_app_state(|state| {
                state.has_seen_welcome = true;
                state.has_responded_to_telemetry = answered;
                state.last_seen_version = Some(if upgraded {
                    "0.0.1".to_string()
                } else {
                    env!("CARGO_PKG_VERSION").to_string()
                });
            })
            .unwrap();
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&["claude"]),
                false,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.available_tools_rx = Some(rx);
            tx.send(DetectedTools {
                tools: AvailableTools::with_tools(&["claude"]),
            })
            .unwrap();
            assert!(app.poll_tool_detection());
            let case = (answered, dnt, upgraded);
            assert_eq!(app.home.telemetry_ask, asks, "{case:?}");
            assert_eq!(app.home.changelog_dialog.is_some(), upgraded, "{case:?}");
            assert_eq!(app.home.has_dialog(), upgraded, "the ask is never a dialog");
        }
    }

    fn start_app_with_claude() -> App {
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&["claude"]),
            false,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.available_tools_rx = Some(rx);
        tx.send(DetectedTools {
            tools: AvailableTools::with_tools(&["claude"]),
        })
        .unwrap();
        assert!(app.poll_tool_detection());
        app
    }

    fn draw_wide(app: &mut App) -> String {
        draw_at(app, 200)
    }

    fn seed_pending_notice(last_seen_version: &str) -> crate::session::test_support::AppDirGuard {
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        update_app_state(|state| {
            state.has_seen_welcome = true;
            state.has_responded_to_telemetry = true;
            state.last_seen_version = Some(last_seen_version.to_string());
            state.setting_notices = vec![pending_attach_mode_notice()];
        })
        .unwrap();
        home
    }

    fn pending_attach_mode_notice() -> crate::session::config::SettingNotice {
        crate::session::config::SettingNotice {
            key: "session.default_attach_mode".to_string(),
            from: "tmux".to_string(),
            to: "fixed".to_string(),
            version: "1.31.0".to_string(),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn startup_shows_a_pending_setting_notice_beside_the_changelog_until_dismissed() {
        let _home = seed_pending_notice("0.0.1");

        let mut app = start_app_with_claude();
        assert!(
            app.home.changelog_dialog.is_some(),
            "the changelog opens too"
        );
        let shown = draw_wide(&mut app);
        assert!(shown.contains("a click outside leaves"), "{shown}");
        app.home.handle_key(KeyEvent::from(KeyCode::Esc), None);
        assert!(app.home.changelog_dialog.is_none());

        app.home
            .handle_key(KeyEvent::from(KeyCode::Char('.')), None);
        assert!(!draw_wide(&mut app).contains("a click outside leaves"));
        assert!(AppStateConfig::load().unwrap().setting_notices.is_empty());

        let mut relaunched = start_app_with_claude();
        assert!(relaunched.home.changelog_dialog.is_none());
        assert!(!draw_wide(&mut relaunched).contains("a click outside leaves"));
    }

    /// Read a signal's disposition; `sigaction` sets while reading, so restore it.
    #[cfg(unix)]
    fn current_disposition(signal: nix::sys::signal::Signal) -> nix::sys::signal::SigHandler {
        use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet};

        let probe = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        // SAFETY: SIG_DFL is async-signal-safe; this runs outside a signal handler.
        let prev = unsafe { sigaction(signal, &probe) }.expect("sigaction query");
        // SAFETY: restoring what was just read is likewise safe.
        unsafe { sigaction(signal, &prev) }.expect("sigaction restore");
        prev.handler()
    }

    #[cfg(unix)]
    fn same_disposition(a: nix::sys::signal::SigHandler, b: nix::sys::signal::SigHandler) -> bool {
        use nix::sys::signal::SigHandler;
        match (a, b) {
            (SigHandler::SigDfl, SigHandler::SigDfl) => true,
            (SigHandler::SigIgn, SigHandler::SigIgn) => true,
            (SigHandler::Handler(f1), SigHandler::Handler(f2)) => f1 as usize == f2 as usize,
            (SigHandler::SigAction(f1), SigHandler::SigAction(f2)) => f1 as usize == f2 as usize,
            _ => false,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_reader_ctrl_c_quits_or_confirms_pending_creation() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut inst = crate::session::Instance::new("retained quit", "/tmp");
        inst.trash();
        inst.source_profile = "test".into();
        crate::session::Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![inst.clone()];
                Ok(())
            })
            .unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&["claude"]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        app.home.selected_session = Some(inst.id.clone());
        app.home.retained_preview = Some(crate::tui::structured_view::embedded::RetainedView::new(
            None, &inst,
        ));
        app.home.retained_focus = Some((inst.id.clone(), inst.lifecycle_generation));
        assert!(app.home.retained_reader_focused());
        let backend = crate::tui::hyperlink::HyperlinkBackend::new(
            crate::tui::terminal_output::Output::default(),
            Default::default(),
        );
        let mut terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 40)),
            },
        )
        .unwrap();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_c, &mut terminal).await.unwrap();
        assert!(app.should_quit);
        app.should_quit = false;
        app.home.pending_creation = Some(crate::tui::home::PendingCreation {
            request: crate::tui::home::CreationRequest {
                data: Default::default(),
                trust_hooks: None,
                trust_review: None,
                skip_on_create: false,
            },
            daemon_id: None,
            request_key: "other-creation".into(),
            origin_epoch: "test".into(),
            cancel_requested: false,
            cancel_sent: false,
            outcome_unknown: false,
            confirmation: None,
            reload_retry_at: None,
        });
        app.handle_key(ctrl_c, &mut terminal).await.unwrap();
        assert!(!app.should_quit);
        assert!(app.home.confirm_dialog.is_some());
        assert!(app.home.is_creation_pending());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_refresh_discards_captured_selection_without_resetting_reader() {
        use crate::acp::state::Event as AcpEvent;
        use axum::{routing::get, Router};
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::get_profile_dir("test").unwrap();
        let mut inst = crate::session::Instance::new("retained selection", "/tmp");
        inst.trash();
        inst.source_profile = "test".into();
        crate::session::Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, groups| {
                *rows = vec![inst.clone()];
                *groups = crate::session::GroupTree::new_with_groups(rows, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        state
            .acp_event_store
            .record(
                &id,
                1,
                &AcpEvent::AgentMessageChunk {
                    text: "OLD-RETAINED\n\n".repeat(80),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let router = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = crate::daemon::DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&["claude"]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let snapshot = state.runtime.publish(&state).await.unwrap().value.clone();
        app.home.session_feed.publish_for_test(
            crate::tui::session_feed::SessionFeedResult::Snapshot(std::sync::Arc::new(snapshot)),
        );
        app.home.apply_session_feed();
        app.home.selected_session = Some(id.clone());
        app.home.retained_preview = Some(crate::tui::structured_view::embedded::RetainedView::new(
            Some(endpoint),
            &inst,
        ));
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(200, 40)).unwrap();
        let theme = crate::tui::styles::Theme::default();
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        // Match the App's invalidation-driven paints: unconditional full redraws
        // can keep this current-thread runtime busy catching up missed ticks.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                ticker.tick().await;
                if app.reconcile_structured_preview() {
                    terminal
                        .draw(|frame| {
                            app.home.render(frame, frame.area(), &theme, None);
                        })
                        .unwrap();
                }
                if app
                    .home
                    .retained_preview
                    .as_ref()
                    .unwrap()
                    .rendered_text(app.home.preview_text_view.pane.width)
                    .is_some_and(|text| text.to_string().contains("OLD-RETAINED"))
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        app.home.retained_focus = Some((id.clone(), inst.lifecycle_generation));
        app.home.retained_scroll_offset = 7;
        terminal
            .draw(|frame| {
                app.home.render(frame, frame.area(), &theme, None);
            })
            .unwrap();
        let pane = app.home.preview_text_view.pane;
        let (x, y) = (pane.y..pane.bottom())
            .find_map(|y| {
                let line: String = (pane.x..pane.right())
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect();
                line.find("OLD-RETAINED").map(|byte| {
                    (
                        pane.x + unicode_width::UnicodeWidthStr::width(&line[..byte]) as u16,
                        y,
                    )
                })
            })
            .expect("retained text must be painted before selecting it");
        assert!(app.home.handle_drag_start(x, y));
        assert!(app.home.handle_drag_move(x + 8, y));
        app.home.handle_drag_end();
        terminal
            .draw(|frame| {
                app.home.render(frame, frame.area(), &theme, None);
            })
            .unwrap();
        assert!(app
            .home
            .preview_copy_text
            .as_ref()
            .is_some_and(|text| text.contains("OLD")));
        terminal
            .draw(|frame| {
                app.home.render(frame, frame.area(), &theme, None);
            })
            .unwrap();
        assert!(
            app.home.preview_selection.is_some(),
            "unchanged repaint keeps selection"
        );
        assert!(app.home.preview_copy_text.is_some());
        for resize in [false, true] {
            let changed_theme = crate::tui::styles::Theme {
                text: ratatui::style::Color::Yellow,
                ..theme.clone()
            };
            terminal = Terminal::new(ratatui::backend::TestBackend::new(
                if resize { 180 } else { 200 },
                40,
            ))
            .unwrap();
            terminal
                .draw(|frame| {
                    app.home.render(
                        frame,
                        frame.area(),
                        if resize { &theme } else { &changed_theme },
                        None,
                    );
                })
                .unwrap();
            assert!(app.home.preview_selection.is_none());
            assert!(app.home.take_preview_copy_text().is_none());
            assert!(app.home.retained_reader_focused());
            assert_eq!(app.home.retained_scroll_offset, 7);
            terminal = Terminal::new(ratatui::backend::TestBackend::new(200, 40)).unwrap();
            terminal
                .draw(|frame| {
                    app.home.render(frame, frame.area(), &theme, None);
                })
                .unwrap();
            assert!(app.home.handle_drag_start(x, y));
            assert!(app.home.handle_drag_move(x + 8, y));
            app.home.handle_drag_end();
            terminal
                .draw(|frame| {
                    app.home.render(frame, frame.area(), &theme, None);
                })
                .unwrap();
            assert!(app
                .home
                .preview_copy_text
                .as_ref()
                .is_some_and(|text| text.contains("OLD")));
        }
        state
            .acp_event_store
            .record(
                &id,
                2,
                &AcpEvent::AgentMessageChunk {
                    text: "NEW-RETAINED".into(),
                    message_id: Some("next".into()),
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                ticker.tick().await;
                if app.reconcile_structured_preview() {
                    terminal
                        .draw(|frame| {
                            app.home.render(frame, frame.area(), &theme, None);
                        })
                        .unwrap();
                }
                if app
                    .home
                    .retained_preview
                    .as_ref()
                    .unwrap()
                    .rendered_text(app.home.preview_text_view.pane.width)
                    .is_some_and(|text| text.to_string().contains("NEW-RETAINED"))
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(app.home.preview_selection.is_none());
        assert!(app.home.take_preview_copy_text().is_none());
        assert!(app.home.retained_reader_focused());
        assert_eq!(app.home.retained_scroll_offset, 7);
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "fixture server failed: {error}");
        }
    }

    /// A failed replacement must not consume the previous view's draft.
    #[tokio::test]
    #[serial_test::serial]
    async fn drain_paste_forwards_to_the_mounted_view_and_keeps_other_targets() {
        let temp = tempfile::TempDir::new().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::get_profile_dir("test").unwrap();
        let mut app = App::new(
            "test",
            crate::tmux::AvailableTools::with_tools(&["claude"]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .expect("app");
        app.home.pending_paste_for_structured_view.insert(
            "s-1".into(),
            PendingStructuredInput::from_parts(Vec::new(), "buffered draft".into()),
        );
        app.home.pending_paste_for_structured_view.insert(
            "s-2".into(),
            PendingStructuredInput::from_parts(Vec::new(), "other target".into()),
        );
        app.home.structured_preview =
            Some(crate::tui::structured_view::embedded::EmbeddedView::for_test("s-1", None));

        // A failed attempt to mount s-2 can leave s-1 mounted.
        app.drain_pending_paste_for_structured_view("s-2").await;
        assert_eq!(
            app.home
                .structured_preview
                .as_ref()
                .unwrap()
                .composer_text(),
            ""
        );
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get("s-1")
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("buffered draft"),
        );

        app.drain_pending_paste_for_structured_view("s-1").await;
        app.drain_pending_paste_for_structured_view("s-1").await;

        let preview = app.home.structured_preview.as_ref().expect("mounted");
        assert_eq!(
            preview.composer_text(),
            "buffered draft",
            "the captured buffer must land in the mounted composer"
        );
        assert!(
            !app.home
                .pending_paste_for_structured_view
                .contains_key("s-1"),
            "a forwarded buffer must be consumed"
        );
        assert_eq!(
            app.home
                .pending_paste_for_structured_view
                .get("s-2")
                .map(PendingStructuredInput::text)
                .as_deref(),
            Some("other target"),
            "another target's unsent draft must survive the drain"
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn ignore_signals_guard_installs_sig_ign_and_restores_prior_disposition() {
        use nix::sys::signal::{SigHandler, Signal};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let _interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();

        let baseline_sigint = current_disposition(Signal::SIGINT);
        let baseline_sigquit = current_disposition(Signal::SIGQUIT);

        let guard = IgnoreSignalsGuard::new();
        assert!(
            same_disposition(current_disposition(Signal::SIGINT), SigHandler::SigIgn),
            "SIGINT should be ignored while the guard is alive"
        );
        assert!(
            same_disposition(current_disposition(Signal::SIGQUIT), SigHandler::SigIgn),
            "SIGQUIT should be ignored while the guard is alive"
        );

        drop(guard);

        assert!(
            same_disposition(current_disposition(Signal::SIGINT), baseline_sigint),
            "SIGINT disposition should be restored after the guard drops"
        );
        assert!(
            same_disposition(current_disposition(Signal::SIGQUIT), baseline_sigquit),
            "SIGQUIT disposition should be restored after the guard drops"
        );
    }

    #[test]
    fn creation_pending_confirms_before_anything_else() {
        assert_eq!(
            quit_intent(KeyModifiers::NONE, true, true),
            QuitIntent::ConfirmDuringCreation,
        );
        assert_eq!(
            quit_intent(KeyModifiers::NONE, true, false),
            QuitIntent::ConfirmDuringCreation,
        );
    }

    #[test]
    fn test_poll_update_check_returns_true_when_update_available() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let update_info = UpdateInfo {
            available: true,
            current_version: "0.4.0".to_string(),
            latest_version: "0.5.0".to_string(),
        };
        tx.send(Ok(update_info)).unwrap();

        let (info, rx_out, received) = poll_update_receiver(Some(rx), None);
        assert!(received);
        assert!(info.is_some());
        assert_eq!(info.as_ref().unwrap().latest_version, "0.5.0");
        assert!(rx_out.is_none()); // Channel consumed
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn burst_char_for_matches_is_burst_candidate_domain() {
        let candidates = [
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            key(KeyCode::Char(' '), KeyModifiers::NONE),
            key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            key(KeyCode::Char('~'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
        ];
        for k in &candidates {
            assert!(App::is_burst_candidate(k));
            assert!(
                App::burst_char_for(k).is_some(),
                "burst_char_for must agree with is_burst_candidate for {:?}",
                k
            );
        }
        assert_eq!(
            App::burst_char_for(&key(KeyCode::Enter, KeyModifiers::NONE)),
            Some('\n'),
            "Enter must map to \\n so embedded sentence-breaks land in the burst"
        );
    }

    #[test]
    fn split_trailing_enter_preserves_embedded_newlines() {
        let burst_keys = vec![
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char('b'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
        ];
        let (paste, enter) = App::split_trailing_enter("a\nb\n", &burst_keys);
        assert_eq!(paste, "a\nb");
        assert!(enter.is_some());
    }

    #[test]
    fn split_trailing_enter_keeps_mid_burst_enter_when_burst_ends_on_char() {
        let burst_keys = vec![
            key(KeyCode::Char('h'), KeyModifiers::NONE),
            key(KeyCode::Char('i'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char('t'), KeyModifiers::NONE),
            key(KeyCode::Char('h'), KeyModifiers::NONE),
            key(KeyCode::Char('e'), KeyModifiers::NONE),
            key(KeyCode::Char('r'), KeyModifiers::NONE),
            key(KeyCode::Char('e'), KeyModifiers::NONE),
        ];
        let (paste, enter) = App::split_trailing_enter("hi\nthere", &burst_keys);
        assert_eq!(paste, "hi\nthere");
        assert!(enter.is_none());
    }

    /// #5766: the Serve key that opened Connections opens the Web dashboard from any row, in
    /// either mode, but a held key stays in Connections. On the offline and outdated takeovers,
    /// where only r and q act, it does nothing. Hold timing is `ConnectionsView`'s own test;
    /// this one checks the hub is opened at the opening press's time.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_serve_key_in_connections_opens_the_web_dashboard_except_on_a_takeover() {
        use crate::tui::dialogs::{ConnectionsView, DaemonAttention as A, DialogResult, WebState};
        use crate::tui::session_feed::SidebarSource;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        for (strict, key) in [
            (
                false,
                KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT),
            ),
            (
                true,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            ),
        ] {
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                true,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            app.home.strict_hotkeys = strict;
            // A held key opens Connections, then never reaches the Serve screen, whose restart
            // and reset use the same key. Times come from `before`, not the wall clock, so a
            // stalled test can't make the hold look like a separate press.
            let before = std::time::Instant::now();
            app.home.handle_key(key, None);
            let hub = app
                .home
                .connections_view
                .as_mut()
                .expect("the key opens Connections");
            let later = |ms| before + std::time::Duration::from_millis(ms);
            assert!(
                matches!(
                    hub.handle_key(key, strict, later(150)),
                    DialogResult::Continue
                ),
                "strict={strict}: a repeat just after the opening press stays"
            );
            let repeat = KeyEvent::new_with_kind(key.code, key.modifiers, KeyEventKind::Repeat);
            for _ in 0..30 {
                app.home.handle_key(repeat, None);
            }
            assert!(app.home.connections_view.is_some(), "strict={strict}: held");
            assert!(app.home.serve_view.is_none(), "strict={strict}: held");
            // The Daemon row comes first and is selected, so Enter would do nothing here.
            app.home.connections_view =
                Some(ConnectionsView::new(Some(A::ReadOnly), WebState::Off));
            app.home.handle_key(key, None);
            assert!(app.home.connections_view.is_none(), "strict={strict}");
            assert!(
                app.home.serve_view.is_some(),
                "strict={strict}: opens the Web dashboard"
            );

            for attention in [
                A::Offline,
                A::Outdated(crate::daemon::DaemonIncarnation::sample("old")),
            ] {
                let case = format!("strict={strict} {attention:?}");
                app.home.serve_view = None;
                app.home.sidebar_source = SidebarSource::Disconnected;
                app.home.offline_attention = attention;
                assert!(!app.handle_runtime_gate_key(key), "{case}");
                assert!(app.home.serve_view.is_none(), "{case}");
                assert!(app.home.connections_view.is_none(), "{case}");
                assert!(app.daemon_restart.is_none(), "{case}");
                assert_eq!(
                    app.home.sidebar_source,
                    SidebarSource::Disconnected,
                    "{case}"
                );
                assert!(
                    matches!(
                        ConnectionsView::offline(attention, None, false).handle_key(
                            key,
                            strict,
                            std::time::Instant::now()
                        ),
                        DialogResult::Continue
                    ),
                    "{case}: the takeover view ignores it"
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn r_restarts_only_a_restartable_daemon_and_reports_the_outcome() {
        use crate::migrations::progress::Event;
        use crate::tui::dialogs::{test_render, DaemonAttention as A};
        use crate::tui::session_feed::{SessionFeed, SessionFeedResult, SidebarSource};
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let r = KeyEvent::from(KeyCode::Char('r'));
        let q = KeyEvent::from(KeyCode::Char('q'));
        let takeover = |app: &mut App| {
            test_render::text(&test_render::draw(110, 40, |frame, theme| {
                app.home.render(frame, frame.area(), theme, None)
            }))
        };
        let mismatched = |app: &mut App, attention| {
            app.home
                .session_feed
                .publish_for_test(SessionFeedResult::Mismatched {
                    attention,
                    summary: "Daemon protocol 3, this aoe 4".into(),
                });
            app.home.apply_session_feed();
        };
        // Drops the reconnect before it can run, so no test autostarts a Daemon.
        let reconnecting = |app: &mut App| {
            assert_eq!(app.home.sidebar_source, SidebarSource::Connecting);
            app.home.session_feed = SessionFeed::new();
        };

        let outdated = A::Outdated(crate::daemon::DaemonIncarnation::sample("old"));
        // A feed mismatch reaches the takeover, and r runs the real restart path. This isolated
        // home has no Daemon, so the one classified is gone and r reconnects instead of failing.
        mismatched(&mut app, outdated);
        let screen = takeover(&mut app);
        assert!(screen.contains("[ r Restart Daemon ]"), "{screen}");
        assert!(!screen.contains("Not responding"), "{screen}");
        assert!(!app.handle_runtime_gate_key(r));
        assert!(app.daemon_restart.is_some());
        assert_eq!(app.home.offline_attention, A::Restarting);
        assert!(takeover(&mut app).contains("Starting restart"));
        // While it runs, neither r nor q interrupts it.
        assert!(!app.handle_runtime_gate_key(r));
        assert!(!app.handle_runtime_gate_key(q));
        assert!(app.daemon_restart.is_some());
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while app.daemon_restart.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "restart never settled"
            );
            app.poll_daemon_restart();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        reconnecting(&mut app);

        // A failed restart shows why, and offers a re-check.
        let (done, result) = tokio::sync::oneshot::channel();
        let (_stage_sender, stage) = tokio::sync::watch::channel(String::new());
        app.home.set_offline_attention(A::Restarting, None);
        app.daemon_restart = Some(DaemonRestart { result, stage });
        assert!(done.send(Err("bind failed".to_owned())).is_ok());
        assert!(app.poll_daemon_restart());
        assert_eq!(app.home.offline_attention, A::RestartFailed);
        let screen = takeover(&mut app);
        assert!(screen.contains("bind failed"), "{screen}");
        assert!(screen.contains("[ r Reconnect ]"), "{screen}");
        // A failed restart may have stopped the Daemon, so r re-checks rather than restarts.
        assert!(!app.handle_runtime_gate_key(r));
        assert!(app.daemon_restart.is_none());
        reconnecting(&mut app);

        // Progress is shown as it arrives; success reconnects without another key.
        let (stage_sender, stage) = tokio::sync::watch::channel(String::new());
        let (done, result) = tokio::sync::oneshot::channel();
        app.home.set_offline_attention(A::Restarting, None);
        app.daemon_restart = Some(DaemonRestart { result, stage });
        stage_sender.send_replace(
            restart_stage_line(Event::Started {
                version: 33,
                name: "isolate",
                position: 1,
                total: 2,
            })
            .unwrap(),
        );
        assert!(app.poll_daemon_restart());
        assert!(takeover(&mut app).contains("Migrating data (1/2): isolate"));
        assert!(!app.poll_daemon_restart(), "no new stage, no redraw");
        assert!(done.send(Ok(())).is_ok());
        assert!(app.poll_daemon_restart());
        assert!(app.daemon_restart.is_none());
        reconnecting(&mut app);

        // Anything this aoe may not restart gets a re-check, never a restart.
        for attention in [A::OutdatedCommand, A::OutdatedManual, A::DaemonNewer] {
            mismatched(&mut app, attention);
            assert!(!app.handle_runtime_gate_key(r));
            assert!(app.daemon_restart.is_none(), "{attention:?}");
            reconnecting(&mut app);
        }

        // A later connectivity failure replaces the mismatch instead of inheriting its action.
        mismatched(&mut app, outdated);
        app.home
            .session_feed
            .publish_for_test(SessionFeedResult::Unavailable("connection refused".into()));
        app.home.apply_session_feed();
        assert_eq!(app.home.offline_attention, A::Offline);
        assert!(takeover(&mut app).contains("[ r Reconnect ]"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn r_in_connections_restarts_a_connected_daemon_on_another_version() {
        use crate::tui::dialogs::{DaemonAttention as A, SkewRemedy};
        use crate::tui::session_feed::{SidebarSource, VersionMismatch};
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let daemon = crate::daemon::DaemonIncarnation::sample("old");
        app.home
            .session_feed
            .set_version_mismatch_for_test(Some(VersionMismatch {
                attention: A::VersionSkew(SkewRemedy::Restart(daemon)),
                detail: "v1.0.0, AoE is v1.0.1".into(),
            }));
        app.home.set_sidebar_source(SidebarSource::Daemon, None);
        assert_eq!(
            app.home.daemon_attention(),
            Some(A::VersionSkew(SkewRemedy::Restart(daemon)))
        );
        app.home
            .handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), None);
        assert!(app.home.connections_view.is_some());
        let action = app
            .home
            .handle_key(KeyEvent::from(KeyCode::Char('r')), None);
        assert_eq!(action, Some(Action::RestartDaemon(daemon)));
        assert!(app.home.connections_view.is_none());

        // A snapshot buffered before the restart must not bring the Daemon state back.
        app.home.session_feed.publish_for_test(
            crate::tui::session_feed::SessionFeedResult::Snapshot(std::sync::Arc::new(
                crate::tui::home::tests::fixture_snapshot(Vec::new(), "test", "test", 1),
            )),
        );
        app.restart_connected_daemon(daemon);
        app.home.apply_session_feed();
        assert!(app.daemon_restart.is_some());
        assert_eq!(app.home.sidebar_source, SidebarSource::Disconnected);
        assert_eq!(app.home.offline_attention, A::Restarting);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while app.daemon_restart.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "restart never settled"
            );
            app.poll_daemon_restart();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        app.home.session_feed = crate::tui::session_feed::SessionFeed::new();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_hidden_with_esc_stays_visible_and_its_failure_is_shown_once() {
        use crate::tui::dialogs::{test_render, DashboardLaunch};
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let mut app = App::new(
            "test",
            AvailableTools::with_tools(&[]),
            true,
            false,
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        use crate::tui::session_feed::SidebarSource;
        let enter = KeyEvent::from(KeyCode::Enter);
        // The whole home screen as the user sees it, including a takeover.
        let home = |app: &mut App| {
            test_render::text(&test_render::draw(110, 40, |frame, theme| {
                app.home.render(frame, frame.area(), theme, None)
            }))
        };
        let screen = |app: &App| {
            let view = app.home.serve_view.as_ref().expect("serve view open");
            test_render::text(&test_render::draw(110, 40, |frame, theme| {
                view.render(frame, frame.area(), theme)
            }))
        };
        // 30s or a little more on a loaded run.
        let elapsed = regex::Regex::new(r"Elapsed: 3\d+s").unwrap();
        // Whether a view is open when the launch fails.
        for view_open in [false, true] {
            let started = std::time::Instant::now() - Duration::from_secs(30);
            app.home.dashboard_launch = Some(DashboardLaunch::tunnel_for_test(started));
            let (settle, launch) = tokio::sync::oneshot::channel();
            app.dashboard_launch = Some(launch);
            // As start_dashboard_launch leaves it: off the Daemon, behind the runtime gate.
            app.home.set_sidebar_source(SidebarSource::Connecting, None);
            assert!(home(&mut app).contains("Enter: back to the Web dashboard start"));

            // Reopened mid-launch through the gate, it counts from the launch and leaves the bound
            // to the App.
            assert!(!app.handle_runtime_gate_key(enter));
            app.home
                .serve_view
                .as_mut()
                .expect("owned launch view")
                .tick();
            assert!(elapsed.is_match(&screen(&app)), "{}", screen(&app));
            if !view_open {
                app.home.handle_key(KeyEvent::from(KeyCode::Esc), None);
                assert!(app.home.serve_view.is_none());
            }

            let log = crate::cli::serve::stdio_redirect_path().unwrap();
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            std::fs::write(&log, "[AOE_START_MARKER]\nbind failed on port 8081\n").unwrap();
            let reason = "Dashboard start failed. Check `aoe logs`.";
            assert!(settle
                .send(Err(crate::tui::dialogs::ServeLaunchFailure::capture(
                    reason.into()
                )))
                .is_ok());
            assert!(app.poll_dashboard_launch());
            if !view_open {
                // Later Daemon activity mustn't stand in for this failure's log lines.
                std::fs::write(&log, "[AOE_START_MARKER]\nlater daemon activity\n").unwrap();
                // A dashboard that came up some other way outranks the stored failure.
                use crate::tui::dialogs::WebState;
                assert_eq!(app.home.connections_web_state(None), WebState::Failed);
                app.home.serve_running = true;
                assert_ne!(app.home.connections_web_state(None), WebState::Failed);
                app.home.serve_running = false;
                // The offline takeover says it didn't start, and Enter, through the gate, shows why.
                assert_eq!(app.home.sidebar_source, SidebarSource::Disconnected);
                let takeover = home(&mut app);
                assert!(
                    takeover.contains("Didn't start \u{00B7} Enter shows why"),
                    "{takeover}"
                );
                assert!(!app.handle_runtime_gate_key(enter));
            }
            let shown = screen(&app);
            assert!(
                shown.contains("Dashboard start failed."),
                "{view_open}: {shown}"
            );
            assert!(
                shown.contains("bind failed on port 8081")
                    && !shown.contains("later daemon activity"),
                "{view_open}: {shown}"
            );
            app.home.handle_key(KeyEvent::from(KeyCode::Esc), None);
            assert!(app.home.dashboard_launch.is_none(), "shown once");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dashboard_stop_preserves_the_observed_incarnation() {
        use std::os::unix::process::CommandExt;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    _ = self.0.kill();
                }
                _ = self.0.wait();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        let fixture = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &fixture.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let spawn = || {
            ChildGuard(
                std::process::Command::new("cat")
                    .arg0("aoe")
                    .arg("serve")
                    .current_dir(fixture.path())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        };
        for state in [
            "retry",
            "retry-unchanged",
            "active",
            "starting",
            "error",
            "owned-failed",
            "owned-unverified",
            "owned-closed",
            "active-unchanged",
            "owned-failed-unchanged",
            "owned-unverified-unchanged",
        ] {
            let mut original = spawn();
            let pid = crate::session::get_app_dir().unwrap().join("serve.pid");
            std::fs::write(&pid, original.0.id().to_string()).unwrap();
            let observed = crate::cli::serve::wait_for_test_daemon(&mut original.0);
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                true,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            use crate::tui::dialogs::{DashboardLaunch, ServeLaunchFailure, ServeView};
            let DashboardLaunch::Running { target, .. } =
                DashboardLaunch::tunnel_for_test(std::time::Instant::now())
            else {
                unreachable!();
            };
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(app_dir.join("serve.mode"), "local").unwrap();
            if let Err(error) = std::fs::remove_file(app_dir.join("serve.url")) {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::NotFound,
                    "clear the previous fixture URL: {error}"
                );
            }
            let owned = state.starts_with("owned-");
            let mut view = if owned {
                app.home.dashboard_launch =
                    Some(DashboardLaunch::tunnel_for_test(std::time::Instant::now()));
                app.home.open_serve();
                app.home.serve_view.take().unwrap()
            } else if state.starts_with("retry") || state == "error" {
                ServeView::for_launch(
                    DashboardLaunch::Failed {
                        target,
                        failure: ServeLaunchFailure {
                            message: "tailscale funnel failed".to_owned(),
                            log_tail: Default::default(),
                            target: None,
                        },
                    },
                    &mut app.home.serve_jobs,
                )
            } else {
                if state.starts_with("active") {
                    std::fs::write(app_dir.join("serve.url"), "http://127.0.0.1:8081").unwrap();
                }
                ServeView::settled(&mut app.home.serve_jobs)
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            if state.starts_with("retry") || state == "error" {
                while !view.tick() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
            }
            app.home.serve_view = Some(view);
            let settle_launch = owned.then(|| {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                app.dashboard_launch = Some(receiver);
                sender
            });
            let transaction = crate::daemon::lifecycle::Transaction::acquire()
                .await
                .unwrap();
            if state.starts_with("retry") {
                assert!(app
                    .home
                    .handle_key(KeyEvent::from(KeyCode::Char('P')), None)
                    .is_none());
            }
            let action = app
                .home
                .handle_key(KeyEvent::from(KeyCode::Char('S')), None)
                .expect("S returns the App-owned stop");
            assert_eq!(action, Action::StopDashboard);
            app.request_dashboard_stop();
            app.home.handle_key(KeyEvent::from(KeyCode::Esc), None);
            assert!(app.home.serve_view.is_none());
            app.handle_runtime_gate_key(KeyEvent::from(KeyCode::Enter));
            assert!(
                app.home.serve_view.is_some(),
                "an owned Stop cannot be reopened"
            );
            let replaced = !state.ends_with("-unchanged");
            let mut successor = if replaced {
                original.0.kill().unwrap();
                original.0.wait().unwrap();
                let mut successor = spawn();
                std::fs::write(&pid, successor.0.id().to_string()).unwrap();
                crate::cli::serve::wait_for_test_daemon(&mut successor.0);
                Some(successor)
            } else {
                None
            };
            if let Some(settle) = settle_launch {
                assert!(app.dashboard_stop.is_none());
                if state == "owned-closed" {
                    drop(settle);
                } else {
                    assert!(settle
                        .send(Err(ServeLaunchFailure {
                            message: "Client reconnect failed".to_owned(),
                            log_tail: Default::default(),
                            target: state.starts_with("owned-failed").then_some(observed),
                        }))
                        .is_ok());
                }
                assert!(app.poll_dashboard_launch());
            }
            drop(transaction);
            tokio::time::timeout(Duration::from_secs(5), async {
                while app.dashboard_stop.is_some() {
                    app.poll_dashboard_stop();
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("App stop did not settle");
            let should_stop = !replaced && !state.contains("unverified");
            if should_stop {
                assert!(
                    original.0.try_wait().unwrap().is_some(),
                    "S from {state} must still stop its verified owner"
                );
                assert!(!pid.exists());
            } else {
                let survivor = successor.as_mut().unwrap_or(&mut original);
                assert!(
                    survivor.0.try_wait().unwrap().is_none(),
                    "S from {state} must not redirect authority to an unowned Daemon"
                );
                assert_eq!(
                    std::fs::read_to_string(&pid).unwrap(),
                    survivor.0.id().to_string()
                );
            }
            let view = app.home.serve_view.as_mut().unwrap();
            let buffer = crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
                view.render(frame, frame.area(), theme)
            });
            let contents: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(
                !contents.contains("Elapsed:"),
                "S from {state} left a reopened view waiting for a settled launch"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unowned_stop_refusal_preserves_connected_feed() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("test").unwrap();
        for (context, stale_owner) in [
            ("pending", false),
            ("closed", false),
            ("preparation", false),
            ("pending", true),
            ("closed", true),
            ("preparation", true),
        ] {
            let mut app = App::new(
                "test",
                AvailableTools::with_tools(&[]),
                true,
                false,
                crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            let _commands = app.home.session_feed.request_driver_for_test();
            app.home
                .set_sidebar_source(crate::tui::session_feed::SidebarSource::Daemon, None);
            app.home.pending_paste = Some("connected draft".to_owned());
            let crate::tui::dialogs::DashboardLaunch::Running { target, .. } =
                crate::tui::dialogs::DashboardLaunch::tunnel_for_test(std::time::Instant::now())
            else {
                unreachable!();
            };
            let transaction = if context == "preparation" {
                None
            } else {
                Some(
                    crate::daemon::lifecycle::Transaction::acquire()
                        .await
                        .unwrap(),
                )
            };
            let failed = || crate::tui::dialogs::DashboardLaunch::Failed {
                target,
                failure: crate::tui::dialogs::ServeLaunchFailure::capture(
                    "tailscale funnel failed".to_owned(),
                ),
            };
            let mut view = match context {
                "preparation" => {
                    let mut view =
                        crate::tui::dialogs::ServeView::settled(&mut app.home.serve_jobs);
                    view.handle_key(KeyEvent::from(KeyCode::Left));
                    view.handle_key(KeyEvent::from(KeyCode::Enter));
                    view
                }
                // A live worker could finish the context job before `S`, which verifies a target.
                "closed" => crate::tui::dialogs::ServeView::for_launch_with_closed_worker(failed()),
                _ => crate::tui::dialogs::ServeView::for_launch(failed(), &mut app.home.serve_jobs),
            };
            if context == "closed" {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !view.tick() {
                    assert!(std::time::Instant::now() < deadline);
                    tokio::task::yield_now().await;
                }
            }
            app.home.serve_view = Some(view);
            if stale_owner {
                app.home.dashboard_launch = Some(
                    crate::tui::dialogs::DashboardLaunch::tunnel_for_test(std::time::Instant::now()),
                );
            }
            assert!(app.dashboard_launch.is_none());
            assert_eq!(app.home.dashboard_launch.is_some(), stale_owner);
            assert!(app.home.session_feed.mutations_available());
            assert!(app.home.session_feed.native_interaction_available());
            if let Some(Action::StopDashboard) = app
                .home
                .handle_key(KeyEvent::from(KeyCode::Char('S')), None)
            {
                app.request_dashboard_stop();
            }
            assert!(
                app.home.session_feed.mutations_available(),
                "{context} stale_owner={stale_owner}: a locally refused S revoked the connected feed"
            );
            assert!(app.home.session_feed.native_interaction_available());
            assert_eq!(
                app.home.sidebar_source,
                crate::tui::session_feed::SidebarSource::Daemon
            );
            assert_eq!(app.home.pending_paste.as_deref(), Some("connected draft"));
            assert!(app.dashboard_stop.is_none());
            assert!(app.dashboard_stop_request.is_none());
            app.request_dashboard_stop();
            assert!(
                app.home.session_feed.mutations_available(),
                "{context} stale_owner={stale_owner}: empty handoff replayed Stop"
            );
            app.home.handle_key(KeyEvent::from(KeyCode::Enter), None);
            assert!(
                app.home.serve_view.is_none(),
                "{context} stale_owner={stale_owner}: refusal left a preparation permanently pending"
            );
            app.home.tick_dialog();
            assert!(app.home.pending_dashboard_launch.is_none());
            drop(transaction);
        }
    }

    #[tokio::test]
    async fn coalesce_preview_wheel_batches_and_preserves_non_matching_and_errors() {
        let m = |kind, column, modifiers| {
            Ok(Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column,
                row: 10,
                modifiers,
            }))
        };
        let win = Duration::from_millis(20);
        let none = KeyModifiers::NONE;

        let mut capped =
            futures_util::stream::iter((0..11).map(|_| m(MouseEventKind::ScrollUp, 50, none)));
        assert_eq!(
            coalesce_preview_wheel(&mut capped, MouseEventKind::ScrollUp, 50, 10, none, 8, win)
                .await
                .0,
            8
        );
        assert_eq!(capped.collect::<Vec<_>>().await.len(), 4);

        let moved_ev = m(MouseEventKind::ScrollUp, 51, none).unwrap();
        let mut with_moved = futures_util::stream::iter(vec![
            m(MouseEventKind::ScrollUp, 50, none),
            Ok(moved_ev.clone()),
        ]);
        let (n, def) = coalesce_preview_wheel(
            &mut with_moved,
            MouseEventKind::ScrollUp,
            50,
            10,
            none,
            8,
            win,
        )
        .await;
        assert_eq!((n, def.unwrap().unwrap()), (2, moved_ev));

        let shifted = m(MouseEventKind::ScrollUp, 50, KeyModifiers::SHIFT).unwrap();
        let mut with_mod = futures_util::stream::iter(vec![
            m(MouseEventKind::ScrollUp, 50, none),
            Ok(shifted.clone()),
        ]);
        let (n, def) = coalesce_preview_wheel(
            &mut with_mod,
            MouseEventKind::ScrollUp,
            50,
            10,
            none,
            8,
            win,
        )
        .await;
        assert_eq!((n, def.unwrap().unwrap()), (2, shifted));

        let mut with_err = futures_util::stream::iter(vec![
            m(MouseEventKind::ScrollUp, 50, none),
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "tty gone",
            )),
        ]);
        let (n, def) = coalesce_preview_wheel(
            &mut with_err,
            MouseEventKind::ScrollUp,
            50,
            10,
            none,
            8,
            win,
        )
        .await;
        assert_eq!(
            (n, def.unwrap().unwrap_err().kind()),
            (2, std::io::ErrorKind::BrokenPipe)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn coalesce_preview_wheel_uses_single_fixed_deadline() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let wheel = || {
            Ok(Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 50,
                row: 10,
                modifiers: KeyModifiers::NONE,
            }))
        };
        let mut stream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        }));
        let producer = tokio::spawn(async move {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if tx.send(wheel()).is_err() {
                    break;
                }
            }
        });
        let (n, def) = coalesce_preview_wheel(
            &mut stream,
            MouseEventKind::ScrollUp,
            50,
            10,
            KeyModifiers::NONE,
            8,
            Duration::from_millis(2),
        )
        .await;
        assert!(
            (2..5).contains(&n),
            "single 2ms deadline should batch >=1 extra notch and close before 5ms burst: {n}"
        );
        assert!(def.is_none());
        producer.abort();
        if let Err(error) = producer.await {
            assert!(error.is_cancelled(), "{error}");
        }
    }
}
