//! The Daemon decides which agent plugins to offer and keeps the dismissals.

use tokio::sync::oneshot;

use crate::acp::client::{locate_daemon, HttpClient};
use crate::plugin::agent_integration::AgentPluginOffer;

/// `None` outside a runtime. The channel closes without a value when the Daemon did not answer.
pub(crate) fn fetch() -> Option<oneshot::Receiver<Vec<AgentPluginOffer>>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (tx, rx) = oneshot::channel();
    runtime.spawn(async move {
        let notices = async {
            let client = HttpClient::new(locate_daemon().await?)?;
            anyhow::Ok(client.agent_plugin_notices().await?)
        };
        match notices.await {
            Ok(notices) => drop(tx.send(notices)),
            Err(error) => {
                tracing::debug!(target: "tui.home", %error, "could not read the agent plugin notices")
            }
        }
    });
    Some(rx)
}

/// A dismissal that fails to save brings the notice back at the next launch.
pub(crate) fn dismiss(plugin_id: String) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let saved = async {
            HttpClient::new(locate_daemon().await?)?
                .mutate(
                    reqwest::Method::POST,
                    "/api/app-state/dismiss-agent-plugin-notice",
                    Some(serde_json::json!({ "plugin_id": plugin_id })),
                )
                .await?;
            anyhow::Ok(())
        };
        if let Err(error) = saved.await {
            tracing::warn!(target: "tui.home", %error, "could not save a dismissed agent plugin notice");
        }
    });
}
