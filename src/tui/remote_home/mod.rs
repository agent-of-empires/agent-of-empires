//! Remote home screen for cross-machine structured-session attach.
mod render;

use std::io::Stdout;

use crate::acp::client::HttpClient;
use crate::daemon::{
    ApiErrorCode, DaemonClientError, DaemonEndpoint, SandboxCleanup, SandboxCleanupStatus,
    SessionResponse,
};
use crate::plugin::ui_state::UiSnapshot;
use crate::session::config::{resolve_theme_name, resolve_theme_palette_mode};
use crate::tui::plugin_ui::{self, SortSpec};
use crate::tui::styles::Theme;
use anyhow::Result;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

#[derive(Debug, Clone)]
pub struct RemoteSession {
    pub id: String,
    pub title: String,
    pub project_path: String,
    pub status: String,
    sandbox_cleanup: Option<SandboxCleanup>,
}

impl RemoteSession {
    fn retryable_cleanup(&self) -> Option<&SandboxCleanup> {
        self.sandbox_cleanup
            .as_ref()
            .filter(|cleanup| cleanup.status == SandboxCleanupStatus::Retryable)
    }

    fn cleanup_guidance(&self) -> Option<&'static str> {
        match self.sandbox_cleanup.as_ref()?.status {
            SandboxCleanupStatus::Retryable => Some(
                "Sandbox may still be running. Press c to retry sandbox cleanup before opening.",
            ),
            SandboxCleanupStatus::Manual => {
                ApiErrorCode::SandboxCleanupRecoveryRequired.sandbox_cleanup_message()
            }
        }
    }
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
    /// Result text is scoped to the session that requested cleanup, even after sorting.
    cleanup_notice: Option<(String, String)>,
    /// `(plugin_id, entry_id)` of the chosen `sort-key`; `None` sorts by title.
    /// Ephemeral, like the web sidebar's.
    active_sort: Option<(String, String)>,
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
            cleanup_notice: None,
            active_sort: None,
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

    fn selected(&self) -> Option<&RemoteSession> {
        self.sessions.get(self.cursor)
    }

    fn cleanup_result(&self) -> Option<&str> {
        let (id, message) = self.cleanup_notice.as_ref()?;
        // If the refresh itself failed, keep the mutation result visible alongside that error.
        (self.selected().is_some_and(|session| &session.id == id) || self.last_error.is_some())
            .then_some(message.as_str())
    }

    fn cleanup_retry_target(&self) -> Option<(&str, &str)> {
        let session = self.selected()?;
        Some((&session.id, &session.retryable_cleanup()?.attempt_id))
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
    refresh(&mut state).await;
    terminal.draw(|f| render::render(f, f.area(), theme, &state))?;
    #[cfg(debug_assertions)]
    crate::tui::app::e2e_render_ack(true)?;

    while let Some(evt) = event_stream.next().await {
        let Ok(evt) = evt else { return Ok(()) };
        let CrosstermEvent::Key(key) = evt else {
            continue;
        };
        #[cfg(debug_assertions)]
        if key.code == KeyCode::F(12) && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
            terminal.draw(|f| render::render(f, f.area(), theme, &state))?;
            crate::tui::app::e2e_render_ack(false)?;
            continue;
        }
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('r') => {
                state.cleanup_notice = None;
                state.loading = true;
                state.status_text = Some("refreshing…".to_string());
                terminal.draw(|f| render::render(f, f.area(), theme, &state))?;
                refresh(&mut state).await;
            }
            KeyCode::Char('s') => state.cycle_sort(),
            KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
            KeyCode::Char('c')
                if key.kind == KeyEventKind::Press && key.modifiers == KeyModifiers::NONE =>
            {
                if let Some((id, attempt_id)) = state.cleanup_retry_target() {
                    let id = id.to_owned();
                    let attempt_id = attempt_id.to_owned();
                    state.cleanup_notice = Some((id.clone(), "Retrying sandbox cleanup…".into()));
                    terminal.draw(|f| render::render(f, f.area(), theme, &state))?;
                    let message = retry_sandbox_cleanup(&state.client, &id, &attempt_id).await;
                    refresh(&mut state).await;
                    state.cleanup_notice = Some((id, message));
                }
            }
            KeyCode::Enter => {
                if let Some(session) = state.selected().filter(|s| s.sandbox_cleanup.is_none()) {
                    let endpoint = state.endpoint.clone();
                    super::structured_view::run_for_endpoint(
                        terminal,
                        event_stream,
                        theme,
                        endpoint,
                        &session.id,
                    )
                    .await?;
                    // Avoid a cursor query that races the live event stream.
                    crate::tui::clear_terminal(terminal)?;
                }
            }
            _ => {}
        }
        terminal.draw(|f| render::render(f, f.area(), theme, &state))?;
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
            sandbox_cleanup: session.sandbox_cleanup,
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
            state.status_text = Some(format!("{} session(s)", state.sessions.len()));
        }
        Err(error) => {
            state.sessions.clear();
            state.cursor = 0;
            state.last_error = Some(error);
            state.status_text = None;
        }
    }
}
async fn retry_sandbox_cleanup(client: &HttpClient, id: &str, attempt_id: &str) -> String {
    let daemon = match client.single_attempt_daemon_client().await {
        Ok(daemon) => daemon,
        Err(error) => return format!("Sandbox cleanup not submitted: {error}"),
    };
    let error = match daemon.retry_sandbox_cleanup(id, attempt_id).await {
        Ok(()) => return "Sandbox cleanup completed.".into(),
        Err(error) => error,
    };
    if let DaemonClientError::Status { status, .. } = &error {
        if *status == reqwest::StatusCode::UNAUTHORIZED {
            client.forget_passphrase_session().await;
        }
        if status.is_client_error() && *status != reqwest::StatusCode::REQUEST_TIMEOUT {
            return format!("Sandbox cleanup refused: {error}");
        }
    }
    format!("Sandbox cleanup outcome unconfirmed: {error}. Press r to refresh.")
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
            sandbox_cleanup: None,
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
    fn retry_target_follows_session_identity_and_excludes_manual_and_plain_stops() {
        let mut state = state();
        let mut retryable = session("retryable");
        retryable.sandbox_cleanup = Some(SandboxCleanup {
            status: SandboxCleanupStatus::Retryable,
            attempt_id: "attempt-from-daemon".into(),
        });
        let mut manual = session("manual");
        manual.sandbox_cleanup = Some(SandboxCleanup {
            status: SandboxCleanupStatus::Manual,
            attempt_id: "not-actionable".into(),
        });
        state.sessions = vec![retryable, manual, session("plain")];
        state.cycle_sort();
        assert_eq!(
            state.cleanup_retry_target(),
            Some(("retryable", "attempt-from-daemon"))
        );
        state.move_cursor(1);
        assert_eq!(state.selected().unwrap().id, "manual");
        assert!(state.cleanup_retry_target().is_none());
        state.move_cursor(1);
        assert_eq!(state.selected().unwrap().id, "plain");
        assert!(state.cleanup_retry_target().is_none());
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
