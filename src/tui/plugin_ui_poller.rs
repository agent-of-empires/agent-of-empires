//! Background fetch for the daemon-owned plugin UI snapshot.

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crate::acp::client::{DiscoveryError, HttpClient, HttpError, ManagerError};
use crate::plugin::ui_state::{TerminalPage, UiSnapshot};
use crate::tui::worker::Worker;

const REFRESH_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default)]
struct PluginUiUpdate {
    status: PluginUiFetch,
}

#[derive(Default)]
enum PluginUiFetch {
    /// A freshly fetched snapshot to apply. Without `terminal_checked` it lacks the home
    /// terminal's row, because the Daemon didn't list its shells.
    Snapshot {
        snapshot: UiSnapshot,
        terminal_checked: bool,
    },
    /// A transient failure: keep the last good snapshot and retry next tick.
    #[default]
    Failed,
    /// The daemon is genuinely gone; clear the snapshot rather than show stale
    /// badges once it stops responding.
    NoDaemon,
    /// The daemon rejected the bearer token; stop polling so the 3s loop does
    /// not turn into repeated IP-wide token lockouts.
    Unauthorized,
}

impl PluginUiUpdate {
    fn snapshot(snapshot: UiSnapshot, terminal_checked: bool) -> Self {
        Self {
            status: PluginUiFetch::Snapshot {
                snapshot,
                terminal_checked,
            },
        }
    }
    fn failed() -> Self {
        Self {
            status: PluginUiFetch::Failed,
        }
    }
    fn no_daemon() -> Self {
        Self {
            status: PluginUiFetch::NoDaemon,
        }
    }
    fn unauthorized() -> Self {
        Self {
            status: PluginUiFetch::Unauthorized,
        }
    }
}

async fn fetch_plugin_ui() -> PluginUiUpdate {
    let endpoint = match crate::acp::client::locate_daemon().await {
        Ok(endpoint) => endpoint,
        Err(ManagerError::EnvOverrideUnauthorized) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                "plugin UI poll stopped: daemon auth rejected"
            );
            return PluginUiUpdate::unauthorized();
        }
        Err(ManagerError::NoDaemonRunning(DiscoveryError::NoLocalDaemon)) => {
            tracing::trace!(target: "tui.plugin_ui", "no daemon for plugin UI");
            return PluginUiUpdate::no_daemon();
        }
        Err(error) => {
            tracing::trace!(target: "tui.plugin_ui", error = %error, "daemon lookup failed");
            return PluginUiUpdate::failed();
        }
    };
    let client = match HttpClient::new(endpoint) {
        Ok(client) => client,
        Err(HttpError::Unauthorized) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                "plugin UI poll stopped: daemon auth rejected"
            );
            return PluginUiUpdate::unauthorized();
        }
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "plugin UI client failed");
            return PluginUiUpdate::failed();
        }
    };
    match fetch_snapshot(&client).await {
        Ok(update) => update,
        Err(HttpError::Unauthorized) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                "plugin UI poll stopped: daemon auth rejected"
            );
            PluginUiUpdate::unauthorized()
        }
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "plugin UI fetch failed");
            PluginUiUpdate::failed()
        }
    }
}

/// The plugins' snapshot with the home terminal's row. The plugins' answer counts even when the
/// Daemon can't list its shells.
async fn fetch_snapshot(client: &HttpClient) -> Result<PluginUiUpdate, HttpError> {
    let mut snapshot = client.plugin_ui_state().await?;
    match client.home_terminal_page().await {
        Err(error) if !matches!(error, HttpError::Unauthorized) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "home terminal check failed");
            Ok(PluginUiUpdate::snapshot(snapshot, false))
        }
        terminal => {
            snapshot.terminal_pages.extend(terminal?);
            Ok(PluginUiUpdate::snapshot(snapshot, true))
        }
    }
}

struct PluginUiPoller {
    worker: Worker<(), PluginUiUpdate>,
}

impl PluginUiPoller {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        if let Err(error) = &runtime {
            tracing::warn!(target: "tui.plugin_ui", error = %error, "plugin UI runtime build failed");
        }
        Self {
            worker: Worker::spawn("aoe-plugin-ui", move |()| match runtime.as_ref() {
                Ok(runtime) => runtime.block_on(fetch_plugin_ui()),
                Err(_) => PluginUiUpdate::default(),
            }),
        }
    }

    fn request_refresh(&self) {
        self.worker.request(());
    }
}

/// Ephemeral view of the active daemon's plugin contributions. The poller
/// clears it when the daemon is genuinely gone, keeps the last good snapshot on
/// transient failures, and stops on a rejected bearer token. The worker thread
/// and its runtime spawn lazily on the first refresh, so a test fixture never spawns one.
pub(crate) struct PluginUiState {
    pub(crate) snapshot: UiSnapshot,
    /// The Daemon's last answer was that it has no home terminal; false before its first one.
    terminal_unavailable: bool,
    poller: Option<PluginUiPoller>,
    pending: bool,
    stopped: bool,
    last_refresh: Instant,
}

impl PluginUiState {
    pub(crate) fn request_refresh(&mut self) {
        if self.stopped || self.pending || self.last_refresh.elapsed() < REFRESH_INTERVAL {
            return;
        }
        self.poller
            .get_or_insert_with(PluginUiPoller::new)
            .request_refresh();
        self.pending = true;
        self.last_refresh = Instant::now();
    }

    pub(crate) fn apply_pending(&mut self) -> bool {
        let Some(poller) = self.poller.as_ref() else {
            return false;
        };
        match poller.worker.try_recv() {
            Ok(update) => {
                self.pending = false;
                match update.status {
                    PluginUiFetch::Snapshot {
                        mut snapshot,
                        terminal_checked,
                    } => {
                        if terminal_checked {
                            let mut pages = snapshot.terminal_pages.iter();
                            self.terminal_unavailable = !pages.any(|page| page.is_home_terminal());
                        } else if !self.terminal_unavailable {
                            let mut shown = self.snapshot.terminal_pages.iter();
                            let row = shown.find(|page| page.is_home_terminal()).cloned();
                            let row = row.unwrap_or_else(|| TerminalPage::home_terminal(None));
                            snapshot.terminal_pages.push(row);
                        }
                        let changed = self.snapshot.entries != snapshot.entries
                            || self.snapshot.terminal_pages != snapshot.terminal_pages;
                        self.snapshot = snapshot;
                        changed
                    }
                    // Keep the last good snapshot so one bad poll does not blank
                    // every row badge or force a redraw.
                    PluginUiFetch::Failed => false,
                    // The daemon is genuinely gone; drop row badges rather than
                    // keep stale ones for a dead local daemon.
                    PluginUiFetch::NoDaemon => {
                        let shown = !self.snapshot.entries.is_empty()
                            || !self.snapshot.terminal_pages.is_empty();
                        self.snapshot = UiSnapshot::default();
                        self.terminal_unavailable = false;
                        shown
                    }
                    // A rejected bearer token cannot recover here; stop instead
                    // of hammering the auth path every 3 seconds.
                    PluginUiFetch::Unauthorized => {
                        self.stopped = true;
                        false
                    }
                }
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                tracing::error!(target: "tui.plugin_ui", "plugin UI worker gone; respawning");
                self.snapshot = UiSnapshot::default();
                self.terminal_unavailable = false;
                self.poller = Some(PluginUiPoller::new());
                self.stopped = false;
                self.pending = false;
                true
            }
        }
    }
}

impl Default for PluginUiState {
    fn default() -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            terminal_unavailable: false,
            poller: None,
            pending: false,
            stopped: false,
            last_refresh: Instant::now() - REFRESH_INTERVAL,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use super::{fetch_snapshot, HttpClient, PluginUiPoller, PluginUiState, PluginUiUpdate};
    use crate::daemon::{DaemonEndpoint, Source};
    use crate::plugin::ui_state::{TerminalPage, UiEntry, UiSnapshot};
    use crate::tui::worker::Worker;
    use aoe_plugin_api::UiSlot;

    fn entry(text: &str) -> UiEntry {
        UiEntry {
            plugin_id: "test.plugin".into(),
            plugin_name: None,
            links_openable: false,
            slot: UiSlot::RowBadge,
            id: "status".into(),
            session_id: Some("session-1".into()),
            payload: serde_json::json!({"text": text}),
        }
    }

    fn snapshot(text: &str, revision: u64) -> UiSnapshot {
        let mut snapshot = UiSnapshot::default();
        snapshot.entries.push(entry(text));
        snapshot.revisions.insert(
            "test.plugin".into(),
            BTreeMap::from([("session-1".into(), revision)]),
        );
        snapshot
    }

    fn answering(update: PluginUiUpdate) -> Option<PluginUiPoller> {
        Some(PluginUiPoller {
            worker: Worker::seeded_for_test("aoe-plugin-ui-poller-test", update),
        })
    }

    fn state(current: UiSnapshot, update: PluginUiUpdate) -> PluginUiState {
        PluginUiState {
            snapshot: current,
            terminal_unavailable: false,
            poller: answering(update),
            pending: true,
            stopped: false,
            last_refresh: Instant::now(),
        }
    }

    #[tokio::test]
    async fn a_failed_terminal_check_keeps_its_row_and_the_plugin_answer_unless_refused() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        let plugins = snapshot("fresh", 1);
        let row = TerminalPage::home_terminal(Some("shell".into()));
        let mut shown = snapshot("old", 0);
        shown.terminal_pages.push(row.clone());
        for (status, kept) in [
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::UNAUTHORIZED, false),
        ] {
            let answer = plugins.clone();
            let app = Router::new()
                .route("/api/plugins/ui-state", get(|| async move { Json(answer) }))
                // Without a body, as the Daemon answers when tmux fails.
                .route("/api/home-terminal", get(move || async move { status }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let client = HttpClient::new(DaemonEndpoint::new(base, None, Source::Env)).unwrap();
            let fetched = fetch_snapshot(&client).await;
            server.abort();
            assert_eq!(fetched.is_ok(), kept);
            if let Ok(update) = fetched {
                let mut state = state(shown.clone(), update);
                assert!(state.apply_pending());
                assert_eq!(state.snapshot.entries, plugins.entries);
                assert_eq!(state.snapshot.terminal_pages, std::slice::from_ref(&row));
            }
        }
    }

    /// A failed check must not offer the row on a Daemon that said it has none.
    #[test]
    fn a_failed_terminal_check_adds_the_row_only_before_the_daemons_first_answer() {
        let answer = |checked| PluginUiUpdate::snapshot(UiSnapshot::default(), checked);
        let mut state = PluginUiState::default();
        for (step, update, rows) in [
            ("no terminal", answer(true), 0),
            ("failed check", answer(false), 0),
            ("Daemon gone", PluginUiUpdate::no_daemon(), 0),
            ("failed check on the next Daemon", answer(false), 1),
        ] {
            state.poller = answering(update);
            state.apply_pending();
            assert_eq!(state.snapshot.terminal_pages.len(), rows, "{step}");
        }
    }

    #[test]
    fn unauthorized_fetch_stops_polling_and_keeps_snapshot() {
        let current = snapshot("current", 1);
        let mut state = state(current.clone(), PluginUiUpdate::unauthorized());

        assert!(!state.apply_pending());
        assert!(state.stopped);
        assert_eq!(state.snapshot.entries, current.entries);
        assert!(!state.pending);
    }
}
