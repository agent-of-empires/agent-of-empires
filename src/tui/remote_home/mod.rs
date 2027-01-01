//! Remote home screen for cross-machine structured-session attach.
mod render;

use std::collections::{HashMap, VecDeque};
use std::io::Stdout;

use crate::acp::client::{HttpClient, HttpError};
use crate::daemon::{
    DaemonClientError, DaemonEndpoint, LeftContainerAcknowledgement, LeftContainerSurface,
    SessionResponse,
};
use crate::plugin::ui_state::UiSnapshot;
use crate::session::config::{resolve_theme_name, resolve_theme_palette_mode};
use crate::tui::dialogs::{DialogResult, InfoDialog};
use crate::tui::plugin_ui::{self, SortSpec};
use crate::tui::styles::Theme;
use anyhow::Result;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub struct RemoteSession {
    pub id: String,
    pub title: String,
    pub project_path: String,
    pub status: String,
    pub left_container: Option<String>,
    pub left_container_count: u64,
}

pub struct RemoteHomeState {
    pub endpoint: DaemonEndpoint,
    client: HttpClient,
    pub sessions: Vec<RemoteSession>,
    pub cursor: usize,
    pub status_text: Option<String>,
    pub last_error: Option<String>,
    pub loading: bool,
    pub plugin_ui: UiSnapshot,
    /// `(plugin_id, entry_id)` of the chosen `sort-key`; `None` sorts by title.
    /// Ephemeral, like the web sidebar's.
    active_sort: Option<(String, String)>,
    left_containers: HashMap<String, u64>,
    left_containers_presented: HashMap<String, u64>,
    left_containers_seeded: bool,
    left_container_queue: VecDeque<(String, u64, String)>,
    info_dialog: Option<(String, Box<InfoDialog>)>,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyAction {
    None,
    Quit,
    Refresh,
    Open(String),
}

struct LeftContainerReceipt {
    id: String,
    count: u64,
    result: Result<LeftContainerAcknowledgement, HttpError>,
}

impl RemoteHomeState {
    pub fn new(endpoint: DaemonEndpoint) -> Result<Self> {
        let client = HttpClient::new(endpoint.clone())?;
        Ok(Self {
            endpoint,
            client,
            sessions: Vec::new(),
            cursor: 0,
            status_text: None,
            last_error: None,
            loading: true,
            plugin_ui: UiSnapshot::default(),
            active_sort: None,
            left_containers: HashMap::new(),
            left_containers_presented: HashMap::new(),
            left_containers_seeded: false,
            left_container_queue: VecDeque::new(),
            info_dialog: None,
        })
    }

    /// The chosen `sort-key`, if the current snapshot still publishes it.
    pub fn active_sort_spec(&self) -> Option<SortSpec> {
        let (plugin_id, entry_id) = self.active_sort.as_ref()?;
        plugin_ui::sort_specs(&self.plugin_ui)
            .into_iter()
            .find(|s| &s.plugin_id == plugin_id && &s.entry_id == entry_id)
    }

    /// Advance title, then each published `sort-key`, then back to title.
    pub fn cycle_sort(&mut self) {
        let specs = plugin_ui::sort_specs(&self.plugin_ui);
        let next = match self.active_sort_spec() {
            None => 0,
            Some(cur) => specs.iter().position(|s| *s == cur).map_or(0, |i| i + 1),
        };
        self.active_sort = specs
            .get(next)
            .map(|s| (s.plugin_id.clone(), s.entry_id.clone()));
        let selected = self.sessions.get(self.cursor).map(|s| s.id.clone());
        self.resort(selected);
    }

    /// Title order, then the active `sort-key` as a stable sort so ties keep
    /// title order. The cursor follows `selected` to its new row.
    fn resort(&mut self, selected: Option<String>) {
        self.sessions.sort_by(|a, b| a.title.cmp(&b.title));
        if let Some(spec) = self.active_sort_spec() {
            let values = plugin_ui::sort_values(&self.plugin_ui, &spec);
            self.sessions.sort_by(|a, b| {
                plugin_ui::compare_sort_values(
                    values.get(a.id.as_str()),
                    values.get(b.id.as_str()),
                    spec.descending,
                )
            });
        }
        if let Some(i) = selected.and_then(|id| self.sessions.iter().position(|s| s.id == id)) {
            self.cursor = i;
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> KeyAction {
        if let Some((_, dialog)) = self.info_dialog.as_mut() {
            if !matches!(dialog.handle_key(key), DialogResult::Continue) {
                self.info_dialog = None;
            }
            // Even q, navigation and Enter belong to the visible modal, not the list.
            return KeyAction::None;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => KeyAction::Quit,
            KeyCode::Char('r') => KeyAction::Refresh,
            KeyCode::Char('s') => {
                self.cycle_sort();
                KeyAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_cursor(1);
                KeyAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_cursor(-1);
                KeyAction::None
            }
            KeyCode::Enter => self
                .sessions
                .get(self.cursor)
                .map_or(KeyAction::None, |session| {
                    KeyAction::Open(session.id.clone())
                }),
            _ => KeyAction::None,
        }
    }

    fn apply_acknowledgements(&mut self, counts: HashMap<String, u64>) {
        for (id, count) in counts {
            let saved = self.left_containers.entry(id).or_default();
            *saved = (*saved).max(count);
        }
        self.left_containers_seeded = true;
    }

    fn queue_left_containers(&mut self) {
        self.left_container_queue.retain(|(id, _, _)| {
            self.sessions
                .iter()
                .any(|session| session.id == *id && session.left_container.is_some())
        });
        if self.info_dialog.as_ref().is_some_and(|(id, _)| {
            !self
                .sessions
                .iter()
                .any(|session| session.id == *id && session.left_container.is_some())
        }) {
            self.info_dialog = None;
        }
        for session in &self.sessions {
            let Some(warning) = &session.left_container else {
                continue;
            };
            let seen = self
                .left_containers
                .get(&session.id)
                .copied()
                .unwrap_or_default()
                .max(
                    self.left_containers_presented
                        .get(&session.id)
                        .copied()
                        .unwrap_or_default(),
                );
            let count = session.left_container_count;
            if count <= seen {
                self.left_container_queue
                    .retain(|(id, _, _)| *id != session.id);
            } else if let Some((_, queued_count, message)) = self
                .left_container_queue
                .iter_mut()
                .find(|(id, _, _)| *id == session.id)
            {
                if count >= *queued_count {
                    *queued_count = count;
                    message.clone_from(warning);
                }
            } else {
                self.left_container_queue
                    .push_back((session.id.clone(), count, warning.clone()));
            }
        }
    }

    fn promote_left_container(&mut self, area: ratatui::layout::Rect) -> Option<(String, u64)> {
        if self.info_dialog.is_some()
            || !self.left_containers_seeded
            || !InfoDialog::left_container_fits(area)
        {
            return None;
        }
        while let Some((id, count, warning)) = self.left_container_queue.pop_front() {
            let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
                continue;
            };
            let seen = self
                .left_containers
                .get(&id)
                .copied()
                .unwrap_or_default()
                .max(
                    self.left_containers_presented
                        .get(&id)
                        .copied()
                        .unwrap_or_default(),
                );
            if count <= seen {
                continue;
            }
            self.info_dialog = Some((
                id.clone(),
                Box::new(InfoDialog::left_container(&session.title, &warning)),
            ));
            return Some((id, count));
        }
        None
    }

    /// Called only after Terminal::draw flushes the frame. Record what was shown before
    /// dispatching, so neither a refresh nor an unanswered write can repeat this occurrence.
    fn acknowledge_presented_left_container(
        &mut self,
        id: String,
        count: u64,
        receipts: &mut JoinSet<LeftContainerReceipt>,
    ) {
        let shown = self
            .left_containers_presented
            .entry(id.clone())
            .or_default();
        *shown = (*shown).max(count);
        // Use this picker's endpoint and credentials, not local Daemon discovery.
        let client = self.client.clone();
        receipts.spawn(async move {
            let result = async {
                let client = client.daemon_client().await?;
                client
                    .acknowledge_left_container(&id, LeftContainerSurface::Tui, count)
                    .await
                    .map_err(HttpError::Daemon)
            }
            .await;
            LeftContainerReceipt { id, count, result }
        });
    }

    /// Only update receipt bookkeeping and, on failure, the footer. The current
    /// dialog owns input until dismissed, regardless of which receipt just finished.
    fn apply_left_container_receipt(&mut self, receipt: LeftContainerReceipt) -> bool {
        let LeftContainerReceipt { id, count, result } = receipt;
        match result {
            Ok(saved) => {
                let acknowledged = self.left_containers.entry(id).or_default();
                *acknowledged = (*acknowledged).max(saved.count);
                false
            }
            Err(HttpError::Daemon(DaemonClientError::Status { status, .. }))
                if status == reqwest::StatusCode::NOT_FOUND =>
            {
                false
            }
            Err(error) => {
                if self
                    .left_containers_presented
                    .get(&id)
                    .is_some_and(|shown| *shown > count)
                    || self
                        .left_containers
                        .get(&id)
                        .is_some_and(|saved| *saved >= count)
                {
                    return false;
                }
                self.status_text = Some(format!(
                    "{} session(s) · Sandbox notice acknowledgement was not saved: {error}",
                    self.sessions.len()
                ));
                true
            }
        }
    }

    pub fn move_cursor(&mut self, delta: i32) {
        let len = self.sessions.len();
        if len == 0 {
            self.cursor = 0;
            return;
        }
        let cur = self.cursor as i32;
        let next = (cur + delta).rem_euclid(len as i32);
        self.cursor = next as usize;
    }
}

/// Set up alternate-screen terminal, run the remote home loop, tear it
/// down. Invoked from `tui::run` when `AOE_DAEMON_URL` is set.
pub async fn run_standalone(endpoint: DaemonEndpoint) -> Result<()> {
    use crossterm::event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    };
    use crossterm::execute;
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    };
    use std::io;
    use std::io::IsTerminal;

    if !io::stdin().is_terminal() {
        anyhow::bail!("stdin is not a terminal; `aoe` needs an interactive TTY");
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    )?;
    // Push the kitty enhancement stack so the remote picker and the
    // structured-view it hands off to see `Shift+Enter` as a distinct
    // KeyEvent (#2362). Best-effort like `TerminalGuard::enter`; the
    // `AOE_DAEMON_URL` flow never enters via `TerminalGuard`.
    #[cfg(unix)]
    let _ = execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
    );
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let mut event_stream = EventStream::new();
    let theme_name = resolve_theme_name();
    let palette_mode = resolve_theme_palette_mode();
    let theme = crate::tui::styles::load_theme_with_mode(&theme_name, palette_mode);

    let result = run(&mut terminal, &mut event_stream, &theme, endpoint).await;

    #[cfg(unix)]
    let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    result
}

async fn run(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    event_stream: &mut EventStream,
    theme: &Theme,
    endpoint: DaemonEndpoint,
) -> Result<()> {
    let mut state = RemoteHomeState::new(endpoint)?;
    let mut receipts = JoinSet::new();
    refresh(&mut state).await;
    draw(terminal, theme, &mut state, &mut receipts)?;
    #[cfg(debug_assertions)]
    crate::tui::app::e2e_render_ack(true)?;

    loop {
        let event = tokio::select! {
            event = event_stream.next() => event,
            Some(receipt) = receipts.join_next() => {
                match receipt {
                    Ok(receipt) => {
                        if state.apply_left_container_receipt(receipt) {
                            // Repaint without promoting a queued modal or changing input ownership.
                            terminal.draw(|f| render::render(f, f.area(), theme, &mut state))?;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(target: "tui.remote_home", %error, "sandbox notice acknowledgement task failed");
                    }
                }
                continue;
            }
        };
        let Some(Ok(evt)) = event else { return Ok(()) };
        let key = match evt {
            CrosstermEvent::Key(key) => key,
            CrosstermEvent::Resize(_, _) => {
                draw(terminal, theme, &mut state, &mut receipts)?;
                continue;
            }
            _ => continue,
        };
        #[cfg(debug_assertions)]
        if key.code == KeyCode::F(12) && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
            draw(terminal, theme, &mut state, &mut receipts)?;
            crate::tui::app::e2e_render_ack(false)?;
            continue;
        }
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match state.handle_key(key) {
            KeyAction::Quit => return Ok(()),
            KeyAction::Refresh => {
                state.loading = true;
                state.status_text = Some("refreshing…".to_string());
                terminal.draw(|f| render::render(f, f.area(), theme, &mut state))?;
                refresh(&mut state).await;
            }
            KeyAction::Open(id) => {
                let endpoint = state.endpoint.clone();
                super::structured_view::run_for_endpoint(
                    terminal,
                    event_stream,
                    theme,
                    endpoint,
                    &id,
                )
                .await?;
                // Avoid a cursor query that races the live event stream.
                crate::tui::clear_terminal(terminal)?;
                refresh(&mut state).await;
            }
            KeyAction::None => {}
        }
        draw(terminal, theme, &mut state, &mut receipts)?;
    }
}

fn draw<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    theme: &Theme,
    state: &mut RemoteHomeState,
    receipts: &mut JoinSet<LeftContainerReceipt>,
) -> std::result::Result<(), B::Error> {
    let mut presented = None;
    terminal.draw(|frame| {
        let area = frame.area();
        presented = state.promote_left_container(area);
        render::render(frame, area, theme, state);
    })?;
    if let Some((id, count)) = presented {
        state.acknowledge_presented_left_container(id, count, receipts);
    }
    Ok(())
}

fn sessions_from_snapshot(wire_sessions: Vec<SessionResponse>) -> Vec<RemoteSession> {
    let mut sessions: Vec<_> = wire_sessions
        .into_iter()
        .filter(|session| session.view == crate::session::View::Structured)
        .map(|session| RemoteSession {
            id: session.id,
            title: session.title,
            project_path: session.project_path,
            status: session.status,
            left_container: session.left_container,
            left_container_count: session.left_container_count,
        })
        .collect();
    sessions.sort_by(|a, b| a.title.cmp(&b.title));
    sessions
}

fn apply_session_result(state: &mut RemoteHomeState, result: Result<Vec<RemoteSession>, String>) {
    match result {
        Ok(sessions) => {
            if state.cursor >= sessions.len() {
                state.cursor = sessions.len().saturating_sub(1);
            }
            state.sessions = sessions;
            state.queue_left_containers();
            state.status_text = Some(format!("{} session(s)", state.sessions.len()));
        }
        Err(error) => {
            state.sessions.clear();
            state.left_container_queue.clear();
            state.info_dialog = None;
            state.cursor = 0;
            state.last_error = Some(error);
            state.status_text = None;
        }
    }
}
async fn refresh(state: &mut RemoteHomeState) {
    state.loading = true;
    state.last_error = None;
    let selected = state.sessions.get(state.cursor).map(|s| s.id.clone());
    let sessions = state
        .client
        .list_sessions(None)
        .await
        .map(|envelope| sessions_from_snapshot(envelope.sessions))
        .map_err(|error| error.to_string());
    apply_session_result(state, sessions);

    state.plugin_ui = match state.client.plugin_ui_state().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "tui.remote_home", "plugin ui-state fetch failed: {error}");
            UiSnapshot::default()
        }
    };
    let acknowledgements = async {
        let client = state.client.daemon_client().await?;
        client
            .left_container_acknowledgements(LeftContainerSurface::Tui)
            .await
            .map_err(HttpError::Daemon)
    }
    .await;
    match acknowledgements {
        Ok(counts) => state.apply_acknowledgements(counts),
        Err(error) => {
            state.left_containers_seeded = false;
            if state.last_error.is_none() {
                state.status_text = Some(format!(
                    "{} session(s) · Could not read sandbox notice acknowledgements: {error}",
                    state.sessions.len()
                ));
            }
        }
    }
    state.resort(selected);
    state.loading = false;
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Source;

    fn session(id: &str) -> RemoteSession {
        RemoteSession {
            id: id.to_string(),
            title: id.to_string(),
            project_path: format!("/tmp/{id}"),
            status: "Stopped".to_string(),
            left_container: None,
            left_container_count: 0,
        }
    }

    fn state() -> RemoteHomeState {
        RemoteHomeState::new(DaemonEndpoint::new(
            "http://127.0.0.1:8080".to_string(),
            None,
            Source::Env,
        ))
        .unwrap()
    }

    #[test]
    fn snapshot_failure_clears_stale_sessions() {
        let mut state = state();
        state.sessions = vec![session("stale")];
        state.cursor = 4;
        state.status_text = Some("stale status".to_string());

        apply_session_result(&mut state, Err("daemon unavailable".to_string()));

        assert!(state.sessions.is_empty());
        assert_eq!(state.cursor, 0);
        assert_eq!(state.last_error.as_deref(), Some("daemon unavailable"));
        assert!(state.status_text.is_none());
    }

    #[tokio::test]
    async fn left_container_projection_renders_modal_and_owns_list_keys() {
        use axum::{routing::post, Json, Router};
        use crossterm::event::KeyModifiers;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            Source::Env,
        );
        let app = Router::new().route(
            "/api/sessions/{id}/left-container-acknowledgement",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["surface"], "tui");
                Json(serde_json::json!({"count": body["count"]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut state = RemoteHomeState::new(endpoint).unwrap();
        let row: SessionResponse = serde_json::from_value(serde_json::json!({
            "id": "alpha", "title": "Alpha", "view": "structured",
            "left_container": "Recover files at endpoint A", "left_container_count": 1,
        }))
        .unwrap();
        let mut rows = sessions_from_snapshot(vec![row.clone()]);
        assert_eq!(
            rows[0].left_container.as_deref(),
            Some("Recover files at endpoint A")
        );
        assert_eq!(rows[0].left_container_count, 1);
        rows.push(session("beta"));
        apply_session_result(&mut state, Ok(rows));
        state.apply_acknowledgements(HashMap::new());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
        let mut receipts = JoinSet::new();
        draw(&mut terminal, &Theme::default(), &mut state, &mut receipts).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Sandbox Container Left Behind"), "{text}");
        assert!(
            text.contains("Alpha: Recover files at endpoint A"),
            "{text}"
        );
        for code in [KeyCode::Char('q'), KeyCode::Down, KeyCode::Char('s')] {
            assert_eq!(
                state.handle_key(KeyEvent::new(code, KeyModifiers::NONE)),
                KeyAction::None
            );
            assert!(state.info_dialog.is_some());
            assert_eq!(state.cursor, 0);
        }
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::None
        );
        assert!(
            state.info_dialog.is_none(),
            "Enter only dismisses, never attaches unseen"
        );
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Open("alpha".into())
        );

        let first = receipts.join_next().await.unwrap().unwrap();
        let mut next = row;
        next.left_container_count = 2;
        let mut rows = sessions_from_snapshot(vec![next]);
        rows.push(session("beta"));
        apply_session_result(&mut state, Ok(rows));
        draw(&mut terminal, &Theme::default(), &mut state, &mut receipts).unwrap();
        assert!(
            state.info_dialog.is_some(),
            "identical text at a new count must reappear"
        );
        let second = receipts.join_next().await.unwrap().unwrap();
        assert_eq!(second.result.as_ref().unwrap().count, 2);
        assert_eq!(first.result.as_ref().unwrap().count, 1);
        // Apply the older reply last, while the newer notice still owns input.
        assert!(!state.apply_left_container_receipt(second));
        assert!(!state.apply_left_container_receipt(first));
        assert_eq!(state.left_containers["alpha"], 2);
        assert_eq!(state.left_containers_presented["alpha"], 2);
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::None
        );
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            KeyAction::Quit
        );
        server.abort();
    }

    #[tokio::test]
    async fn left_container_receipts_preserve_seen_count_and_visible_input_ownership() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = DaemonEndpoint::new(
                format!("http://{}", listener.local_addr().unwrap()),
                None,
                Source::Env,
            );
            let app = Router::new().route(
                "/api/sessions/{id}/left-container-acknowledgement",
                post(move || async move {
                    (
                        status,
                        Json(if status == StatusCode::OK {
                            serde_json::json!({"count": 3})
                        } else {
                            serde_json::json!({"error": "refused"})
                        }),
                    )
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut state = RemoteHomeState::new(endpoint).unwrap();
            let mut warning = session("stale");
            warning.left_container = Some("Recover files".into());
            warning.left_container_count = 2;
            apply_session_result(&mut state, Ok(vec![warning]));
            state.apply_acknowledgements([("stale".into(), 1)].into());
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
            let mut receipts = JoinSet::new();
            draw(&mut terminal, &Theme::default(), &mut state, &mut receipts).unwrap();
            assert!(state.left_container_queue.is_empty());
            assert_eq!(state.left_containers["stale"], 1);
            let receipt = receipts.join_next().await.unwrap().unwrap();
            assert_eq!(
                state.apply_left_container_receipt(receipt),
                status == StatusCode::INTERNAL_SERVER_ERROR
            );
            assert_eq!(
                state.left_containers["stale"],
                if status == StatusCode::OK { 3 } else { 1 }
            );
            assert_eq!(state.left_containers_presented["stale"], 2);
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                assert!(state.status_text.as_deref().unwrap().contains("not saved"));
            }
            let enter = KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
            assert_eq!(state.handle_key(enter), KeyAction::None);
            assert_eq!(state.handle_key(enter), KeyAction::Open("stale".into()));
            server.abort();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refresh_lists_sessions_through_a_passphrase_session() {
        use crate::acp::client::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);

        let daemon = TestDaemon::start(PASSPHRASE).await;
        let mut state = RemoteHomeState::new(daemon.endpoint.clone()).unwrap();
        refresh(&mut state).await;
        assert_eq!(state.last_error, None);
        assert_eq!(state.sessions.len(), 1);

        let wrong = TestDaemon::start("other").await;
        let mut state = RemoteHomeState::new(wrong.endpoint.clone()).unwrap();
        refresh(&mut state).await;
        assert!(state.last_error.is_some());
        assert!(state.sessions.is_empty());
    }
}
