//! The `initialize` request aoe sends and the wait for the agent's reply.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    ClientCapabilities, ClientSessionCapabilities, CompactionCapabilities, ElicitationCapabilities,
    ElicitationFormCapabilities, ElicitationUrlCapabilities, FileSystemCapabilities,
    Implementation, InitializeRequest, NoticeCapabilities, PlanCapabilities, SubagentCapabilities,
};
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};
use tracing::warn;

use super::errors::AcpError;
use crate::acp::agent_profiles::AgentProfile;

/// A fork needs both a requested parent and the agent's fork capability. A
/// requested fork the agent cannot run fails the spawn rather than starting an
/// empty session the user would take for a fork.
pub(crate) fn should_fork(fork_from: Option<&str>, agent_advertises_fork: bool) -> bool {
    fork_from.is_some_and(|s| !s.is_empty()) && agent_advertises_fork
}

/// `client_info` is mandatory: a strict backend rejects the empty strings that
/// omitting it serializes to (#2767).
pub(super) fn build_initialize_request(profile: &AgentProfile) -> InitializeRequest {
    let capabilities = ClientCapabilities::new()
        .fs(FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true))
        .terminal(true)
        // Form mode re-enables claude-agent-acp's AskUserQuestion, which it
        // otherwise blacklists; URL mode lets MCP servers send the user to a
        // link (OAuth). Both route to `handle_elicitation_request`.
        .elicitation(
            ElicitationCapabilities::new()
                .form(ElicitationFormCapabilities::new())
                .url(ElicitationUrlCapabilities::new()),
        )
        // Without this the adapter must not send `notice` updates, and instead
        // folds each advisory into a bold-label agent message that reads as the
        // model's own prose. Compaction makes claude-agent-acp send typed
        // `compaction_update`s carrying the retained summary instead of
        // "Compacting..." text.
        .session(
            ClientSessionCapabilities::new()
                .notices(NoticeCapabilities::new())
                .compaction(CompactionCapabilities::new()),
        )
        // Without this the adapter sends only the legacy id-less `plan`, and
        // never `plan_removed`, so `/clear` leaves the old checklist up.
        .plan(PlanCapabilities::new())
        // Each subagent then arrives as a child session on this connection.
        .subagents(profile.supports_subagents.then(SubagentCapabilities::new));
    InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(capabilities)
        .client_info(
            Implementation::new("agent-of-empires", env!("CARGO_PKG_VERSION"))
                .title("Agent of Empires"),
        )
}

/// Bounded so a wedged agent (the `npx -y` first-run download stall) returns a
/// typed error instead of parking the supervisor. `install_binary` points the
/// timeout message at the configured agent's own install command.
pub(super) async fn wait_for_handshake(
    session_label: &str,
    ready_rx: oneshot::Receiver<Result<(), AcpError>>,
    child: Option<&Arc<Mutex<tokio::process::Child>>>,
    install_binary: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), AcpError> {
    let timeout = std::time::Duration::from_secs(30);
    let end = deadline.unwrap_or_else(|| tokio::time::Instant::now() + timeout);
    match tokio::time::timeout_at(end, ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(e))) => {
            warn!(target: "acp.protocol", session = %session_label, "ACP handshake failed: {e}");
            collect_child_failure(child).await;
            Err(e)
        }
        Ok(Err(_canceled)) => Err(AcpError::Spawn(
            "ACP connection task ended before completing the initialize handshake".into(),
        )),
        Err(_) if deadline.is_some() => Err(AcpError::AttachTimedOut),
        Err(_elapsed) => {
            warn!(
                target: "acp.protocol",
                session = %session_label,
                "ACP handshake timed out after {}s",
                timeout.as_secs()
            );
            if let Some(child) = child {
                let mut guard = child.lock().await;
                let _ = guard.kill().await;
            }
            let install_hint = crate::acp::install_hints::install_hint_for(install_binary)
                .unwrap_or("install the adapter for the configured agent and re-run");
            Err(AcpError::Spawn(format!(
                "agent did not complete the ACP initialize handshake within {}s. \
                 Common causes: the adapter is still downloading on first run, \
                 or the configured agent command isn't a real ACP server. \
                 Try `{}` and re-run.",
                timeout.as_secs(),
                install_hint
            )))
        }
    }
}

pub(super) async fn collect_child_failure(child: Option<&Arc<Mutex<tokio::process::Child>>>) {
    if let Some(child) = child {
        let mut guard = child.lock().await;
        if let Ok(Some(status)) = guard.try_wait() {
            warn!(target: "acp.protocol", "agent process exited early: status={status}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2767: a strict backend rejects an empty client_name/client_version.
    #[test]
    fn handshake_wire_shapes() {
        let req = build_initialize_request(&crate::acp::agent_profiles::CLAUDE);
        let info = req.client_info.expect("client_info must be set");
        assert_eq!(info.name, "agent-of-empires");
        assert!(!info.version.is_empty());

        // Pins the fork wire keys against upstream serde drift. An upstream
        // rename would make the capability read absent (a silent `session/new`
        // downgrade) or fail the response parse, and the fake agent sends these
        // exact keys, so it would otherwise mask the drift.
        {
            use agent_client_protocol::v1::schema::{ForkSessionResponse, SessionCapabilities};

            let caps: SessionCapabilities =
                serde_json::from_value(serde_json::json!({ "fork": {} })).expect("caps parse");
            assert!(caps.fork.is_some());
            // Absent fork must read as not-forkable, the resume-only shape.
            let no_fork: SessionCapabilities =
                serde_json::from_value(serde_json::json!({})).expect("empty caps parse");
            assert!(no_fork.fork.is_none());

            let resp: ForkSessionResponse =
                serde_json::from_value(serde_json::json!({ "sessionId": "child-123" }))
                    .expect("fork response parse");
            assert_eq!(resp.session_id.0.as_ref(), "child-123");
        }
    }

    /// Any `_meta.jetbrains.air` makes claude-agent-acp treat aoe as the AIR
    /// client, which strips the text and `rawOutput` of a Read that names a
    /// path (the Read card would show only "completed").
    #[test]
    fn initialize_does_not_declare_the_air_extension() {
        let wire = serde_json::to_value(build_initialize_request(
            &crate::acp::agent_profiles::CLAUDE,
        ))
        .expect("serialize");
        assert_eq!(
            wire.pointer("/clientCapabilities/_meta/jetbrains"),
            None,
            "AIR client mode changes tool output: {wire}"
        );
    }

    /// The adapter silently falls back to its legacy shapes unless these exact
    /// keys are advertised (#4242, #5532). Every other test builds its own
    /// update, so a drift here would kill the feature with the suite green.
    #[test]
    fn initialize_advertises_the_session_capabilities() {
        let wire = serde_json::to_value(build_initialize_request(
            &crate::acp::agent_profiles::CLAUDE,
        ))
        .expect("serialize");
        for pointer in [
            "/clientCapabilities/session/notices",
            "/clientCapabilities/session/compaction",
            "/clientCapabilities/plan",
        ] {
            assert_eq!(
                wire.pointer(pointer),
                Some(&serde_json::json!({})),
                "{pointer} missing from {wire}"
            );
        }
    }

    #[test]
    fn initialize_advertises_form_and_url_elicitation() {
        let wire = serde_json::to_value(build_initialize_request(
            &crate::acp::agent_profiles::CLAUDE,
        ))
        .expect("serialize");
        for pointer in [
            "/clientCapabilities/elicitation/form",
            "/clientCapabilities/elicitation/url",
        ] {
            assert_eq!(
                wire.pointer(pointer),
                Some(&serde_json::json!({})),
                "{pointer} missing from {wire}"
            );
        }
    }

    /// Declaring `subagents` moves every child's traffic off the root session
    /// id, so only profiles that handle child sessions may advertise it.
    #[test]
    fn initialize_advertises_subagents_only_for_supporting_profiles() {
        use crate::acp::agent_profiles::{CLAUDE, CODEX, OPENCODE};
        let supported = Some(serde_json::json!({}));
        for (profile, expected) in [
            (&CLAUDE, supported.clone()),
            (&CODEX, supported),
            (&OPENCODE, None),
        ] {
            let wire = serde_json::to_value(build_initialize_request(profile)).expect("serialize");
            assert_eq!(
                wire.pointer("/clientCapabilities/subagents").cloned(),
                expected,
                "{}: {wire}",
                profile.key
            );
        }
    }
}
