//! Background fetch for the daemon-owned plugin UI snapshot.

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crate::acp::client::{DiscoveryError, HttpClient, HttpError, ManagerError, PluginCommandView};
use crate::plugin::ui_state::UiSnapshot;
use crate::tui::worker::Worker;

const REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const INVOKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct PluginUiUpdate {
    status: PluginUiFetch,
}

#[derive(Default)]
enum PluginUiFetch {
    /// A freshly fetched snapshot and command list to apply.
    Snapshot {
        snapshot: UiSnapshot,
        commands: Vec<PluginCommandView>,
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
    fn snapshot(snapshot: UiSnapshot, commands: Vec<PluginCommandView>) -> Self {
        Self {
            status: PluginUiFetch::Snapshot { snapshot, commands },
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
    let snapshot = match client.plugin_ui_state().await {
        Ok(snapshot) => snapshot,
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
    match client.plugin_commands().await {
        Ok(commands) => PluginUiUpdate::snapshot(snapshot, commands),
        Err(HttpError::Unauthorized) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                "plugin UI poll stopped: daemon auth rejected"
            );
            PluginUiUpdate::unauthorized()
        }
        Err(error) => {
            tracing::debug!(
                target: "tui.plugin_ui",
                error = %error,
                "plugin command list fetch failed"
            );
            PluginUiUpdate::failed()
        }
    }
}

async fn invoke_plugin_command(fqid: &str, session_id: &str) -> bool {
    let endpoint = match crate::acp::client::locate_daemon().await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "daemon lookup failed");
            return false;
        }
    };
    let client = match HttpClient::new(endpoint) {
        Ok(client) => client,
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", error = %error, "plugin command client failed");
            return false;
        }
    };
    match client.invoke_plugin_command(fqid, session_id).await {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(target: "tui.plugin_ui", fqid, error = %error, "plugin command invoke failed");
            false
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
#[cfg(test)]
pub(crate) struct InvokeSeam {
    calls: std::sync::Mutex<Vec<(String, String)>>,
    result: bool,
}

#[cfg(test)]
impl InvokeSeam {
    pub(crate) fn new(result: bool) -> Self {
        Self {
            calls: std::sync::Mutex::new(Vec::new()),
            result,
        }
    }

    pub(crate) fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

pub(crate) struct PluginUiState {
    pub(crate) snapshot: UiSnapshot,
    pub(crate) commands: Vec<PluginCommandView>,
    poller: Option<PluginUiPoller>,
    pending: bool,
    stopped: bool,
    last_refresh: Instant,
    #[cfg(test)]
    pub(crate) invoke_seam: Option<std::sync::Arc<InvokeSeam>>,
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
                    PluginUiFetch::Snapshot { snapshot, commands } => {
                        let changed = self.snapshot.entries != snapshot.entries
                            || self.snapshot.terminal_pages != snapshot.terminal_pages
                            || self.commands != commands;
                        self.snapshot = snapshot;
                        self.commands = commands;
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
                        self.commands.clear();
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
                self.commands.clear();
                self.poller = Some(PluginUiPoller::new());
                self.stopped = false;
                self.pending = false;
                true
            }
        }
    }

    /// Run a plugin command in `session_id`. True when the daemon accepted it.
    pub(crate) fn invoke_command(&self, fqid: &str, session_id: &str) -> bool {
        #[cfg(test)]
        if let Some(seam) = &self.invoke_seam {
            seam.calls
                .lock()
                .unwrap()
                .push((fqid.to_string(), session_id.to_string()));
            return seam.result;
        }
        let fqid = fqid.to_string();
        let session_id = session_id.to_string();
        let log_fqid = fqid.clone();
        let worker = Worker::spawn("aoe-plugin-command-invoke", move |()| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(invoke_plugin_command(&fqid, &session_id)),
                Err(error) => {
                    tracing::warn!(
                        target: "tui.plugin_ui",
                        error = %error,
                        "plugin command runtime build failed"
                    );
                    false
                }
            }
        });
        worker.request(());
        match worker.recv_timeout(INVOKE_TIMEOUT) {
            Ok(ok) => ok,
            Err(error) => {
                tracing::debug!(
                    target: "tui.plugin_ui",
                    fqid = %log_fqid,
                    error = %error,
                    "plugin command invoke did not finish"
                );
                false
            }
        }
    }
}

impl Default for PluginUiState {
    fn default() -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            commands: Vec::new(),
            poller: None,
            pending: false,
            stopped: false,
            last_refresh: Instant::now() - REFRESH_INTERVAL,
            #[cfg(test)]
            invoke_seam: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use super::{PluginUiPoller, PluginUiState, PluginUiUpdate};
    use crate::plugin::ui_state::{UiEntry, UiSnapshot};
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

    fn state(current: UiSnapshot, update: PluginUiUpdate) -> PluginUiState {
        PluginUiState {
            snapshot: current,
            commands: Vec::new(),
            poller: Some(PluginUiPoller {
                worker: Worker::seeded_for_test("aoe-plugin-ui-poller-test", update),
            }),
            pending: true,
            stopped: false,
            last_refresh: Instant::now(),
            invoke_seam: None,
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
