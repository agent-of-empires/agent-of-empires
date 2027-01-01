//! `agent-of-empires send` subcommand implementation

use anyhow::{bail, Result};
use clap::Args;

use crate::acp::client::http::PromptDispositionWire;
use crate::acp::client::{HttpClient, HttpError};
use crate::cli::daemon_start::require_daemon;
use crate::server::session_service::TerminalPromptBlocker;
use crate::session::StartBlocked;

#[derive(Args)]
pub struct SendArgs {
    /// Session ID or title
    identifier: String,

    /// Message to send to the agent
    message: String,

    /// Fail loud on dead/stopped sessions instead of auto-respawning. Default
    /// behavior is to revive the session so a `send` after a crash or stop
    /// just works; pass this for scripts that want the previous bail-out.
    #[arg(long = "no-revive")]
    no_revive: bool,
}

#[tracing::instrument(target = "cli.send", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, args: SendArgs) -> Result<()> {
    if args.message.trim().is_empty() {
        bail!("Message cannot be empty");
    }

    let client = HttpClient::new(require_daemon().await?)?;
    let profile = resolve_profile(&client, profile).await?;
    let mut sessions = client.list_sessions(None).await?.sessions;
    sessions.retain(|s| s.profile == profile);
    let session = super::resolve_session(&args.identifier, &sessions)?;

    // A prompt reaches the structured surface only where the Daemon carries one; every other
    // Session takes its message as terminal input.
    let surfaces = client.session_surfaces(&session.id).await?;
    let result = if surfaces.structured.prompt != "none" {
        client
            .prompt(
                &session.id,
                &args.message,
                None,
                args.no_revive,
                crate::daemon::PromptOrigin::Cli,
            )
            .await
            .map(|dispatch| match dispatch.disposition {
                PromptDispositionWire::Sent => "Sent",
                PromptDispositionWire::Steered => "Steered into",
                PromptDispositionWire::Queued => "Queued",
                PromptDispositionWire::Replayed => "Already accepted",
            })
    } else {
        client
            .send_message(&session.id, &args.message, args.no_revive)
            .await
            .map(|()| "Sent")
    };
    let verb = result.map_err(|e| refusal(e, &session.id))?;
    println!("{verb} message to '{}'", session.title);
    Ok(())
}

/// Validate against and default from the daemon, through the client that carries its credentials.
pub(super) async fn resolve_profile(client: &HttpClient, profile: &str) -> Result<String> {
    let daemon = client.daemon_client().await?;
    if profile.is_empty() {
        return Ok(daemon.default_profile().await?);
    }
    if !daemon
        .runtime_info()
        .await?
        .profiles
        .iter()
        .any(|p| p == profile)
    {
        bail!("Profile '{profile}' does not exist");
    }
    Ok(profile.to_string())
}

/// The client carries only a validated refusal code, so the wording lives here.
fn refusal(error: HttpError, identifier: &str) -> anyhow::Error {
    let HttpError::Server { body, .. } = &error else {
        return error.into();
    };
    match body.as_str() {
        "session_not_running" => anyhow::anyhow!(
            "Session is not running. Start it first with: aoe session start {identifier}"
        ),
        "input_line_busy" => anyhow::anyhow!(
            "Someone has typed text into {identifier}'s input box and not sent it. Send or clear \
             it in the terminal, then retry."
        ),
        "input_line_unreadable" => anyhow::anyhow!(crate::tmux::InputLine::UNREADABLE_MESSAGE),
        "agent_blocked" => anyhow::anyhow!(
            "{identifier}'s agent is showing a dialog of its own. Answer it in the terminal, then \
             retry."
        ),
        "agent_folder_not_trusted" => anyhow::anyhow!(TerminalPromptBlocker::FolderNotTrusted),
        "agent_folder_trust_refused" => anyhow::anyhow!(TerminalPromptBlocker::FolderTrustRefused),
        "agent_bypass_not_accepted" => anyhow::anyhow!(TerminalPromptBlocker::BypassNotAccepted),
        "session_archived" => anyhow::anyhow!(StartBlocked::Archived),
        "session_trashed" => anyhow::anyhow!(StartBlocked::Trashed),
        "surface_unavailable" => anyhow::anyhow!(
            "{identifier} runs in Structured view only and has no terminal. Open it in the Web \
             dashboard, or run `aoe acp attach -- {}`. Nothing was sent.",
            shell_words::quote(identifier)
        ),
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::ApiErrorCode;
    use crate::daemon::DaemonEndpoint;
    use crate::server::api::{api_error_with_code_header, start_blocked_response};
    use axum::{extract::Path, routing::post, Router};

    /// Drives the real client against the refusals the daemon actually emits.
    #[tokio::test]
    async fn refusals_survive_the_real_client() {
        let app = Router::new().route(
            "/api/sessions/{id}/send",
            post(|Path(id): Path<String>| async move {
                match id.as_str() {
                    "archived" => start_blocked_response(StartBlocked::Archived),
                    "trashed" => start_blocked_response(StartBlocked::Trashed),
                    "dead" => api_error_with_code_header(
                        ApiErrorCode::SessionNotRunning,
                        "Terminal session is not running",
                    ),
                    "drafted" => api_error_with_code_header(ApiErrorCode::InputLineBusy, "busy"),
                    "blocked" => {
                        api_error_with_code_header(ApiErrorCode::AgentBlocked, "agent blocked")
                    }
                    "untrusted" => {
                        api_error_with_code_header(ApiErrorCode::AgentFolderNotTrusted, "trust?")
                    }
                    "structured" => {
                        api_error_with_code_header(ApiErrorCode::SurfaceUnavailable, "no terminal")
                    }
                    _ => api_error_with_code_header(ApiErrorCode::StartFailed, "boom"),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(DaemonEndpoint::new(
            format!("http://{address}"),
            Some("secret".to_string()),
            crate::daemon::Source::Env,
        ))
        .unwrap();

        for (id, expected) in [
            (
                "dead",
                "Session is not running. Start it first with: aoe session start dead",
            ),
            (
                "drafted",
                "Someone has typed text into drafted's input box and not sent it. Send or clear \
                 it in the terminal, then retry.",
            ),
            (
                "blocked",
                "blocked's agent is showing a dialog of its own. Answer it in the terminal, then \
                 retry.",
            ),
            (
                "untrusted",
                &TerminalPromptBlocker::FolderNotTrusted.to_string(),
            ),
            ("archived", "session is archived; unarchive it first"),
            ("trashed", "session is in trash; restore it first"),
            (
                "structured",
                "structured runs in Structured view only and has no terminal. Open it in the Web \
                 dashboard, or run `aoe acp attach -- structured`. Nothing was sent.",
            ),
        ] {
            let error = client.send_message(id, "hi", true).await.unwrap_err();
            assert_eq!(refusal(error, id).to_string(), expected);
        }
        let error = client.send_message("other", "hi", true).await.unwrap_err();
        assert!(refusal(error, "other").to_string().contains("start_failed"));
        server.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn profile_lookup_keeps_passphrase_credentials() {
        use crate::acp::client::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};

        let daemon = TestDaemon::start(PASSPHRASE).await;
        let client = HttpClient::new(daemon.endpoint.clone()).unwrap();

        assert_eq!(resolve_profile(&client, "").await.unwrap(), "default");
        assert_eq!(resolve_profile(&client, "work").await.unwrap(), "work");
        let error = resolve_profile(&client, "nope").await.unwrap_err();
        assert_eq!(error.to_string(), "Profile 'nope' does not exist");
        assert_eq!(daemon.logins(), 1);
    }
}
