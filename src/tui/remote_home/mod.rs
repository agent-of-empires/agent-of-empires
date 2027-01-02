//! Remote home screen for cross-machine structured-session attach.
mod render;

use crate::tui::terminal_output::{FrameId, FrameOutcome, Output};

use crate::acp::client::HttpClient;
use crate::daemon::DaemonEndpoint;
use crate::daemon::SessionResponse;
use crate::plugin::ui_state::UiSnapshot;
use crate::session::config::{resolve_theme_name, resolve_theme_palette_mode};
use crate::tui::plugin_ui::{self, SortSpec};
use crate::tui::styles::Theme;
use anyhow::Result;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyCode, KeyEventKind};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

#[derive(Debug, Clone)]
pub struct RemoteSession {
    pub id: String,
    pub title: String,
    pub project_path: String,
    pub status: String,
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
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() {
        anyhow::bail!("stdin is not a terminal; `aoe` needs an interactive TTY");
    }

    // Nested structured views borrow this owner; returning to the picker keeps raw input.
    // On exit/unwind the guard restores input before the executor's worker joins.
    let clipboard = super::clipboard::Executor::new()?;
    let mut guard = super::TerminalGuard::<CrosstermBackend<Output>>::enter(true, false)?;
    guard.clipboard = Some(clipboard.stop_handle());
    guard.terminal = Some(crate::tui::terminal_output::Terminal::new(
        CrosstermBackend::new(Output::default()),
    )?);
    let mut event_stream = EventStream::new();
    let theme_name = resolve_theme_name();
    let palette_mode = resolve_theme_palette_mode();
    let theme = crate::tui::styles::load_theme_with_mode(&theme_name, palette_mode);

    run(
        guard
            .terminal
            .as_mut()
            .expect("standalone terminal initialized"),
        &mut event_stream,
        &theme,
        endpoint,
    )
    .await
}

async fn run(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    event_stream: &mut EventStream,
    theme: &Theme,
    endpoint: DaemonEndpoint,
) -> Result<()> {
    let mut state = RemoteHomeState::new(endpoint)?;
    refresh(&mut state).await;
    #[cfg(debug_assertions)]
    crate::tui::app::e2e_render_ack(true)?;
    let mut pending_frame: Option<(FrameId, (usize, Option<String>))> = None;
    let mut presented_cursor: Option<(usize, Option<String>)> = None;
    record_draw(
        draw(terminal, theme, &state)?,
        selection(&state),
        &mut pending_frame,
        &mut presented_cursor,
    );

    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(120));
    loop {
        let evt = tokio::select! {
            event = event_stream.next() => {
                let Some(event) = event else { return Ok(()); };
                let Ok(event) = event else { return Ok(()); };
                event
            }
            _ = ticker.tick() => {
                if crate::tui::terminal_output::needs_redraw() {
                    record_draw(
                        draw(terminal, theme, &state)?,
                        selection(&state),
                        &mut pending_frame,
                        &mut presented_cursor,
                    );
                }
                continue;
            }
        };
        let CrosstermEvent::Key(key) = evt else {
            continue;
        };
        #[cfg(debug_assertions)]
        if key.code == KeyCode::F(12) && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
            crate::tui::app::e2e_render_ack(false)?;
            record_draw(
                draw(terminal, theme, &state)?,
                selection(&state),
                &mut pending_frame,
                &mut presented_cursor,
            );
            continue;
        }
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('r') => {
                state.loading = true;
                state.status_text = Some("refreshing…".to_string());
                record_draw(
                    draw(terminal, theme, &state)?,
                    selection(&state),
                    &mut pending_frame,
                    &mut presented_cursor,
                );
                refresh(&mut state).await;
            }
            KeyCode::Char('s') => state.cycle_sort(),
            KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
            KeyCode::Enter if presented_cursor.as_ref() == Some(&selection(&state)) => {
                if let Some(session) = state.sessions.get(state.cursor).cloned() {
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
                    crate::tui::terminal_output::request_redraw();
                }
                pending_frame = None;
                presented_cursor = None;
            }
            _ => {}
        }
        record_draw(
            draw(terminal, theme, &state)?,
            selection(&state),
            &mut pending_frame,
            &mut presented_cursor,
        );
    }
}

fn selection(state: &RemoteHomeState) -> (usize, Option<String>) {
    (
        state.cursor,
        state
            .sessions
            .get(state.cursor)
            .map(|session| session.id.clone()),
    )
}

fn record_draw(
    outcome: FrameOutcome,
    cursor: (usize, Option<String>),
    pending: &mut Option<(FrameId, (usize, Option<String>))>,
    presented: &mut Option<(usize, Option<String>)>,
) {
    if let Some(frame) = outcome.captured {
        *pending = Some((frame, cursor));
        *presented = None;
    }
    if let Some((frame, cursor)) = pending.as_ref() {
        if outcome.presented == Some(*frame) {
            *presented = Some(cursor.clone());
            *pending = None;
        }
    }
}

fn draw(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    theme: &Theme,
    state: &RemoteHomeState,
) -> Result<FrameOutcome> {
    crate::tui::terminal_output::frame(|redraw| {
        if redraw {
            crate::tui::clear_terminal(terminal)?;
        }
        terminal.draw(|f| render::render(f, f.area(), theme, state))?;
        Ok(())
    })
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
