//! The Daemon decides which agent plugins to offer and keeps the dismissals.

use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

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

/// A dismissal that fails to save brings the notice back at the next check.
pub(crate) fn dismiss(plugin_id: String, tool: String) -> Option<JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(runtime.spawn(async move {
        let saved = async {
            HttpClient::new(locate_daemon().await?)?
                .mutate(
                    reqwest::Method::POST,
                    "/api/app-state/dismiss-agent-plugin-notice",
                    Some(serde_json::json!({ "plugin_id": plugin_id, "tool": tool })),
                )
                .await?;
            anyhow::Ok(())
        };
        if let Err(error) = saved.await {
            tracing::warn!(target: "tui.home", %error, "could not save a dismissed agent plugin notice");
        }
    }))
}

/// Lets dismissals still on their way reach the Daemon before the runtime stops.
/// `false` when some did not finish in time.
pub(crate) async fn drain(pending: Vec<JoinHandle<()>>) -> bool {
    let all = futures_util::future::join_all(pending);
    let finished = tokio::time::timeout(Duration::from_secs(5), all)
        .await
        .is_ok();
    if !finished {
        tracing::warn!(target: "tui.home", "quit before a dismissed agent plugin notice was saved");
    }
    finished
}

#[cfg(test)]
mod tests {
    use axum::routing::{get, post};

    #[tokio::test]
    #[serial_test::serial]
    async fn a_dismissal_reaches_the_daemon() {
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let app = axum::Router::new()
            .route("/api/sessions", get(|| async { "[]" }))
            .route(
                "/api/app-state/dismiss-agent-plugin-notice",
                post(
                    |axum::Json(body): axum::Json<serde_json::Value>| async move {
                        sent.send(body).unwrap();
                        gate.notified().await;
                        axum::Json(serde_json::json!({ "ok": true }))
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_URL", &url)]);

        let pending = super::dismiss("acme.zz".into(), "claude".into()).expect("inside a runtime");
        let wait = std::time::Duration::from_secs(10);
        let body = tokio::time::timeout(wait, received.recv()).await.unwrap();
        assert_eq!(
            body,
            Some(serde_json::json!({ "plugin_id": "acme.zz", "tool": "claude" }))
        );
        let mut drain = std::pin::pin!(super::drain(vec![pending]));
        assert!(futures_util::poll!(drain.as_mut()).is_pending());
        release.notify_one();
        assert!(tokio::time::timeout(wait, drain).await.unwrap());
        server.abort();
    }
}
