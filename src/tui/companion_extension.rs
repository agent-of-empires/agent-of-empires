//! Companion extension requests run on a worker thread against the Daemon, so
//! the TUI asks the same endpoint as every other Client.

use std::sync::mpsc;

use crate::acp::client::HttpClient;
use crate::daemon::{AgentExtensionDecision, AgentExtensionOffer, AgentExtensionOfferQuery};

fn spawn<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> mpsc::Receiver<Result<T, String>> {
    let (tx, rx) = mpsc::channel();
    let worker = move || {
        let _ = tx.send(work());
    };
    if let Err(error) = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(worker)
    {
        tracing::warn!(target: "tui.companion_extension", %error, "could not start the request worker");
    }
    rx
}

/// Ask the Daemon for the pending offer of one tool. `None` when there is
/// nothing to ask.
pub(crate) fn fetch_offer(
    profile: String,
    path: String,
    tool: String,
    sandbox: bool,
) -> mpsc::Receiver<Result<Option<AgentExtensionOffer>, String>> {
    spawn("aoe-extension-offer", move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(async move {
            let query = AgentExtensionOfferQuery {
                tool,
                profile,
                path,
                sandbox: Some(sandbox),
                inherited_tool: None,
            };
            let endpoint = crate::acp::client::locate_daemon()
                .await
                .map_err(|error| error.to_string())?;
            let client = HttpClient::new(endpoint)
                .map_err(|error| error.to_string())?
                .daemon_client()
                .await
                .map_err(|error| error.to_string())?;
            client
                .agent_extension_offer(&query)
                .await
                .map_err(|error| error.to_string())
        })
    })
}

/// Send the user's answer for one offered extension to the Daemon.
pub(crate) fn submit_decision(body: AgentExtensionDecision) -> mpsc::Receiver<Result<(), String>> {
    spawn("aoe-extension-decision", move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(async move {
            let endpoint = crate::acp::client::locate_daemon()
                .await
                .map_err(|error| error.to_string())?;
            let client = HttpClient::new(endpoint)
                .map_err(|error| error.to_string())?
                .daemon_client()
                .await
                .map_err(|error| error.to_string())?;
            client
                .decide_agent_extension(&body)
                .await
                .map_err(|error| error.to_string())
        })
    })
}
