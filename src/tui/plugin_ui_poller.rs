//! Background fetch for the daemon-owned plugin UI snapshot.

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crate::acp::client::{DiscoveryError, HttpClient, HttpError, ManagerError, PluginCommandView};
use crate::plugin::ui_state::{TerminalPage, UiSnapshot};
use crate::tui::worker::Worker;

const REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const INVOKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct PluginUiUpdate {
    status: PluginUiFetch,
    /// The browser origin to resolve relative plugin links against. Only a
    /// successful snapshot replaces it; a failed fetch keeps the last origin.
    dashboard_url: Option<String>,
}

#[derive(Default)]
enum PluginUiFetch {
    /// A freshly fetched snapshot to apply. Without `terminal_checked` it lacks the home
    /// terminal's row, because the Daemon didn't list its shells. `commands` is `Some` when the
    /// command list was fetched successfully and `None` when only the UI
    /// snapshot succeeded, so a catalog failure keeps the last command list.
    Snapshot {
        snapshot: UiSnapshot,
        terminal_checked: bool,
        commands: Option<Vec<PluginCommandView>>,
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
    fn snapshot<S>(snapshot: UiSnapshot, terminal_checked: bool, commands: S) -> Self
    where
        S: Into<Option<Vec<PluginCommandView>>>,
    {
        Self {
            status: PluginUiFetch::Snapshot {
                snapshot,
                terminal_checked,
                commands: commands.into(),
            },
            dashboard_url: None,
        }
    }
    fn failed() -> Self {
        Self {
            status: PluginUiFetch::Failed,
            dashboard_url: None,
        }
    }
    fn no_daemon() -> Self {
        Self {
            status: PluginUiFetch::NoDaemon,
            dashboard_url: None,
        }
    }
    fn unauthorized() -> Self {
        Self {
            status: PluginUiFetch::Unauthorized,
            dashboard_url: None,
        }
    }
    fn with_dashboard_url(mut self, dashboard_url: Option<String>) -> Self {
        if matches!(self.status, PluginUiFetch::Snapshot { .. }) {
            self.dashboard_url = dashboard_url;
        }
        self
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
    let dashboard_url = endpoint.dashboard_url().map(str::to_owned);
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
    combine_ui_fetch(
        fetch_snapshot(&client).await,
        client.plugin_commands().await,
    )
    .with_dashboard_url(dashboard_url)
}

/// The plugins' snapshot with the home terminal's row, and whether the Daemon listed its shells.
/// The plugins' answer counts even when it can't.
async fn fetch_snapshot(client: &HttpClient) -> Result<(UiSnapshot, bool), HttpError> {
    let mut snapshot = client.plugin_ui_state().await?;
    match client.home_terminal_page().await {
        Ok(terminal) => {
            snapshot.terminal_pages.extend(terminal);
            Ok((snapshot, true))
        }
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "home terminal check failed");
            Ok((snapshot, false))
        }
    }
}

/// Combine the two daemon fetches. A successful snapshot is published even
/// when the command list fetch fails (including a 401), keeping the last
/// command list; only a snapshot auth rejection stops polling.
fn combine_ui_fetch(
    snapshot: Result<(UiSnapshot, bool), HttpError>,
    commands: Result<Vec<PluginCommandView>, HttpError>,
) -> PluginUiUpdate {
    let (snapshot, terminal_checked) = match snapshot {
        Ok(fetched) => fetched,
        Err(HttpError::Unauthorized) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                "plugin UI poll stopped: daemon auth rejected"
            );
            return PluginUiUpdate::unauthorized();
        }
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "plugin UI fetch failed");
            return PluginUiUpdate::failed();
        }
    };
    let commands = match commands {
        Ok(commands) => Some(commands),
        Err(error) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                error = %error,
                "plugin command list fetch failed; keeping last command list"
            );
            None
        }
    };
    PluginUiUpdate::snapshot(snapshot, terminal_checked, commands)
}

async fn invoke_plugin_command(fqid: &str, session_id: &str) -> Result<(), HttpError> {
    let endpoint = match crate::acp::client::locate_daemon().await {
        Ok(endpoint) => endpoint,
        Err(crate::acp::client::ManagerError::EnvOverrideUnauthorized) => {
            tracing::debug!(target: "tui.plugin_ui", "daemon auth rejected");
            return Err(HttpError::Unauthorized);
        }
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "daemon lookup failed");
            return Err(HttpError::NotSent);
        }
    };
    let client = match HttpClient::new(endpoint) {
        Ok(client) => client,
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "plugin command client failed");
            return Err(error);
        }
    };
    match client.invoke_plugin_command(fqid, session_id).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", fqid, error = %error, "plugin command invoke failed");
            Err(error)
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

#[cfg(test)]
pub(crate) struct InvokeSeam {
    calls: std::sync::Mutex<Vec<(String, String)>>,
    result: std::sync::Mutex<Option<Result<(), HttpError>>>,
}

#[cfg(test)]
impl InvokeSeam {
    pub(crate) fn new<R>(result: R) -> Self
    where
        R: IntoInvokeResult,
    {
        Self {
            calls: std::sync::Mutex::new(Vec::new()),
            result: std::sync::Mutex::new(Some(result.into_invoke_result())),
        }
    }

    pub(crate) fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

#[cfg(test)]
pub(crate) trait IntoInvokeResult {
    fn into_invoke_result(self) -> Result<(), HttpError>;
}

#[cfg(test)]
impl IntoInvokeResult for bool {
    fn into_invoke_result(self) -> Result<(), HttpError> {
        if self {
            Ok(())
        } else {
            Err(HttpError::Transport)
        }
    }
}

#[cfg(test)]
impl IntoInvokeResult for Result<(), HttpError> {
    fn into_invoke_result(self) -> Result<(), HttpError> {
        self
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
    pub(crate) commands: Vec<PluginCommandView>,
    /// Browser-reachable origin of the active daemon, for resolving relative
    /// plugin links. Kept across transient fetch failures.
    pub(crate) dashboard_url: Option<String>,
    poller: Option<PluginUiPoller>,
    pending: bool,
    stopped: bool,
    last_refresh: Instant,
    /// The Daemon's last seen plugin revision.
    registry_revision: Option<String>,
    registry_moved: bool,
    pub(crate) pending_invoke: Option<Worker<(), Result<(), HttpError>>>,
    #[cfg(test)]
    pub(crate) invoke_seam: Option<std::sync::Arc<InvokeSeam>>,
}

impl PluginUiState {
    /// Whether the Daemon replaced its plugin registry since the last call.
    pub(crate) fn take_registry_moved(&mut self) -> bool {
        std::mem::take(&mut self.registry_moved)
    }

    /// The last seen revision; `None` before the first poll and from an older Daemon.
    pub(crate) fn plugin_revision(&self) -> Option<String> {
        self.registry_revision
            .clone()
            .filter(|seen| !seen.is_empty())
    }

    /// A successful snapshot from an older Daemon explicitly omitted the revision.
    pub(crate) fn sends_no_revision(&self) -> bool {
        self.registry_revision.as_deref() == Some("")
    }

    /// Makes the next poll count as a change, so the plugins are reloaded.
    pub(crate) fn recheck_registry(&mut self) {
        self.registry_revision = None;
    }

    #[cfg(test)]
    pub(crate) fn seed_registry_revision(&mut self, plugin_revision: &str) {
        let snapshot = UiSnapshot {
            plugin_revision: plugin_revision.to_owned(),
            ..UiSnapshot::default()
        };
        self.poller = Some(PluginUiPoller {
            worker: Worker::seeded_for_test(
                "aoe-plugin-ui-seeded",
                PluginUiUpdate::snapshot(snapshot, true, None),
            ),
        });
    }

    #[cfg(test)]
    pub(crate) fn seed_failed_refresh(&mut self) {
        self.poller = Some(PluginUiPoller {
            worker: Worker::seeded_for_test("aoe-plugin-ui-failed", PluginUiUpdate::failed()),
        });
    }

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
                let dashboard_url = update.dashboard_url;
                match update.status {
                    PluginUiFetch::Snapshot {
                        mut snapshot,
                        terminal_checked,
                        commands,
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
                        let commands_changed = commands
                            .as_ref()
                            .map(|next| *next != self.commands)
                            .unwrap_or(false);
                        let changed = self.snapshot.entries != snapshot.entries
                            || self.snapshot.terminal_pages != snapshot.terminal_pages
                            || commands_changed;
                        // The first one seen counts too: an install may precede this poll.
                        let revision = Some(std::mem::take(&mut snapshot.plugin_revision));
                        self.registry_moved |= self.registry_revision != revision;
                        self.registry_revision = revision;
                        self.snapshot = snapshot;
                        self.dashboard_url = dashboard_url;
                        if let Some(commands) = commands {
                            self.commands = commands;
                        }
                        changed
                    }
                    // Keep the last good snapshot so one bad poll does not blank
                    // every row badge or force a redraw.
                    PluginUiFetch::Failed => false,
                    // The daemon is genuinely gone; drop row badges rather than
                    // keep stale ones for a dead local daemon.
                    PluginUiFetch::NoDaemon => {
                        let shown = !self.snapshot.entries.is_empty()
                            || !self.snapshot.terminal_pages.is_empty()
                            || !self.commands.is_empty();
                        self.snapshot = UiSnapshot::default();
                        self.terminal_unavailable = false;
                        self.commands.clear();
                        self.registry_revision = None;
                        self.dashboard_url = None;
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
                self.commands.clear();
                self.dashboard_url = None;
                self.poller = Some(PluginUiPoller::new());
                self.stopped = false;
                self.pending = false;
                true
            }
        }
    }

    /// Start a plugin command in `session_id`. Returns immediately; the daemon
    /// result is collected by `poll_invoke` during normal polling. In tests the
    /// seam answers synchronously.
    pub(crate) fn invoke_command(&mut self, fqid: &str, session_id: &str) -> Result<(), HttpError> {
        if self.pending_invoke.is_some() {
            return Err(HttpError::PluginJobActive);
        }
        #[cfg(test)]
        if let Some(seam) = &self.invoke_seam {
            seam.calls
                .lock()
                .unwrap()
                .push((fqid.to_string(), session_id.to_string()));
            return seam.result.lock().unwrap().take().unwrap_or(Ok(()));
        }
        let fqid = fqid.to_string();
        let session_id = session_id.to_string();
        let log_fqid = fqid.clone();
        let worker = Worker::spawn("aoe-plugin-command-invoke", move |()| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(async {
                    match tokio::time::timeout(
                        INVOKE_TIMEOUT,
                        invoke_plugin_command(&fqid, &session_id),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            tracing::debug!(
                                target: "tui.plugin_ui",
                                fqid = %fqid,
                                "plugin command invoke timed out"
                            );
                            Err(HttpError::Transport)
                        }
                    }
                }),
                Err(error) => {
                    tracing::warn!(
                        target: "tui.plugin_ui",
                        error = %error,
                        "plugin command runtime build failed"
                    );
                    Err(HttpError::NotSent)
                }
            }
        });
        worker.request(());
        tracing::debug!(target: "tui.plugin_ui", fqid = %log_fqid, "plugin command invoke started");
        self.pending_invoke = Some(worker);
        Ok(())
    }

    /// Collect a finished plugin command invocation, if any.
    pub(crate) fn poll_invoke(&mut self) -> Option<Result<(), HttpError>> {
        let worker = self.pending_invoke.as_ref()?;
        match worker.try_recv() {
            Ok(result) => {
                self.pending_invoke = None;
                Some(result)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending_invoke = None;
                Some(Err(HttpError::Transport))
            }
        }
    }
}

impl Default for PluginUiState {
    fn default() -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            terminal_unavailable: false,
            commands: Vec::new(),
            dashboard_url: None,
            poller: None,
            pending: false,
            stopped: false,
            last_refresh: Instant::now() - REFRESH_INTERVAL,
            registry_revision: None,
            registry_moved: false,
            pending_invoke: None,
            #[cfg(test)]
            invoke_seam: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use super::{
        combine_ui_fetch, fetch_snapshot, HttpClient, HttpError, InvokeSeam, PluginUiPoller,
        PluginUiState, PluginUiUpdate,
    };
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
            commands: Vec::new(),
            dashboard_url: None,
            poller: answering(update),
            pending: true,
            stopped: false,
            last_refresh: Instant::now(),
            pending_invoke: None,
            invoke_seam: None,
            registry_revision: None,
            registry_moved: false,
        }
    }

    #[tokio::test]
    async fn a_failed_terminal_check_keeps_its_row_and_the_plugin_answer() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        let plugins = snapshot("fresh", 1);
        let row = TerminalPage::home_terminal(Some("shell".into()));
        let mut shown = snapshot("old", 0);
        shown.terminal_pages.push(row.clone());
        for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::UNAUTHORIZED] {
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
            let update = combine_ui_fetch(fetched, Ok(Vec::new()));
            let mut state = state(shown.clone(), update);
            assert!(state.apply_pending(), "{status}");
            assert_eq!(state.snapshot.entries, plugins.entries);
            assert_eq!(state.snapshot.terminal_pages, std::slice::from_ref(&row));
        }
    }

    /// A failed check must not offer the row on a Daemon that said it has none.
    #[test]
    fn a_failed_terminal_check_adds_the_row_only_before_the_daemons_first_answer() {
        let answer =
            |checked| combine_ui_fetch(Ok((UiSnapshot::default(), checked)), Ok(Vec::new()));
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

    #[test]
    fn catalog_auth_failure_keeps_publishing_the_snapshot() {
        let snap = snapshot("fresh", 2);
        // Commands rejected with 401 after the snapshot succeeded: the
        // snapshot is published and polling continues.
        let update = combine_ui_fetch(Ok((snap, true)), Err(HttpError::Unauthorized));
        let mut ui_state = state(snapshot("current", 1), update);
        assert!(ui_state.apply_pending());
        assert!(!ui_state.stopped);
        assert_eq!(ui_state.snapshot.entries[0], entry("fresh"));
        assert!(ui_state.commands.is_empty());

        // Snapshot auth rejection still stops the poll.
        let update = combine_ui_fetch(Err(HttpError::Unauthorized), Ok(Vec::new()));
        let mut ui_state = state(snapshot("current", 1), update);
        assert!(!ui_state.apply_pending());
        assert!(ui_state.stopped);
    }

    #[test]
    fn dashboard_origin_follows_a_snapshot_and_clears_when_the_daemon_is_gone() {
        let mut state = PluginUiState::default();
        let origin = "http://127.0.0.1:8080/?token=secret";
        state.poller = answering(
            PluginUiUpdate::snapshot(snapshot("fresh", 1), true, Vec::new())
                .with_dashboard_url(Some(origin.into())),
        );
        assert!(state.apply_pending());
        assert_eq!(state.dashboard_url.as_deref(), Some(origin));

        state.poller = answering(PluginUiUpdate::failed());
        assert!(!state.apply_pending());
        assert_eq!(state.dashboard_url.as_deref(), Some(origin));

        state.poller = answering(PluginUiUpdate::no_daemon());
        assert!(state.apply_pending());
        assert_eq!(state.dashboard_url, None);
    }

    #[test]
    fn pending_invocation_retention() {
        let mut state = PluginUiState::default();

        // First invocation: seeded worker with a known result.
        let first_worker = Worker::seeded_for_test("aoe-plugin-command-invoke", Ok(()));
        state.pending_invoke = Some(first_worker);

        // Second invocation while first is pending returns PluginJobActive.
        let result = state.invoke_command("plugin.acme.desks.open", "session-1");
        assert!(matches!(result, Err(HttpError::PluginJobActive)));

        // poll_invoke retains the first result and clears the pending slot.
        assert!(matches!(state.poll_invoke(), Some(Ok(()))));
        assert!(state.pending_invoke.is_none());

        // Collecting it cleared the pending slot, so a new invoke is accepted.
        // The seam keeps this hermetic: without one the real path spawns a
        // worker that locates the developer's daemon.
        state.invoke_seam = Some(std::sync::Arc::new(InvokeSeam::new(true)));
        assert!(state
            .invoke_command("plugin.acme.desks.open", "session-1")
            .is_ok());
    }
}
