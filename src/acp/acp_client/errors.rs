//! `AcpError`, its classifiers, and the ACP wire errors aoe synthesizes.

use crate::acp::approvals::ApprovalDecision;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("agent spawn failed: {0}")]
    Spawn(String),
    /// The agent refused to start for want of a login.
    #[error("agent spawn failed: {0}")]
    AuthRequired(String),
    /// aoe could not set up its pinned copy of `adapter`, or the agent CLI it drives.
    /// `repair` is the `doctor --fix` line that selects this exact adapter.
    #[error("Couldn't set up `{adapter}`: {message}")]
    AdapterSetup {
        adapter: String,
        repair: String,
        message: String,
    },
    /// The agent CLI a pinned adapter drives, such as `claude`, isn't installed.
    #[error("{message}")]
    AgentCliMissing { agent: String, message: String },
    /// aoe's copy of a pinned adapter can't start until the user acts on `reason`.
    #[error("agent spawn failed: {message}")]
    AdapterUnavailable {
        adapter: String,
        reason: crate::acp::state::AdapterUnavailable,
        /// The `doctor --fix` line that selects this exact adapter, when one helps.
        repair: Option<String>,
        message: String,
    },
    /// Its own variant because POSIX cannot tell a missing cwd from a missing
    /// binary at the libc level, and the UI needs a different banner (#1089).
    #[error("project path no longer exists: {path}")]
    ProjectPathMissing { path: PathBuf },
    /// The handshake completed but the adapter failed `agent_compat`'s policy.
    /// The event_tx a failed `AcpClient::spawn` opened is never delivered, so
    /// the structured detail has to ride out of band on the error. Boxed to
    /// keep `AcpError` small on the Ok path.
    #[error("incompatible agent: {0}")]
    IncompatibleAgent(Box<IncompatibleAgentError>),
    /// Typed so the caller parks on `RateLimit` + `Stopped { rate_limited }`
    /// instead of burning the respawn budget against the same limit.
    #[error("agent is rate-limited during startup: {}", .0.status)]
    RateLimited(Box<crate::acp::state::RateLimitInfo>),
    /// The plugin's adapter definition changed after setup admitted it; nothing started.
    #[error("plugin `{plugin_id}` changed its adapter while the session was starting")]
    AdapterDefinitionChanged { plugin_id: String },
    /// The runner's proxy launch config could not be written; no proxy ran.
    #[error("proxy launch config: {0}")]
    ProxyLaunchConfig(String),
    /// An fs root no longer opens the directory the sandbox container was created against.
    #[error("fs root {path} is not the directory this session's container was created against; recreate it from the web dashboard (More > Recreate container)")]
    FsRootIdentityMismatch { path: PathBuf },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("runner attach handshake timed out")]
    AttachTimedOut,
    #[error("runner attach handshake was interrupted")]
    AttachInterrupted,
    #[error("The session is busy. Try again in a moment.")]
    RegistryBusy,
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("agent process exited unexpectedly")]
    AgentExited,
    #[error("client task is not running")]
    NotRunning,
    #[error("The agent is not ready. Try again when it is ready.")]
    ConnectionUnavailable(crate::acp::state::AcpConnectionUnavailability),
    #[error(transparent)]
    Establishment(#[from] crate::acp::establishment::EstablishmentRefusal),
    #[error("{0}")]
    RetainedRuntimeUnavailable(Box<crate::process::worker_registry::ControlAdmissionRefusal>),
    #[error("no pending approval with that nonce")]
    UnknownNonce,
    #[error("agent did not offer a {0:?} option")]
    NoMatchingOption(ApprovalDecision),
    /// The pending elicitation survives so the client can correct and
    /// resubmit rather than the question aborting (#2100).
    #[error("submitted answer is invalid: {0}")]
    InvalidAnswer(String),
    /// The reset did not establish a durably confirmed replacement.
    #[error("conversation reset failed: {0}")]
    ResetFailed(String),
    #[error(
        "The agent may have started a new conversation. Your saved messages are still available."
    )]
    ResetOutcomeUnknown,
    /// The adapter refused the mode or does not advertise it, or the host does not admit it.
    /// A connection lost before the answer is `AgentExited`, not a refusal.
    #[error("mode not applied: {0}")]
    ModeNotApplied(String),
    /// The adapter did not answer a mode switch in time; it may still apply.
    #[error("mode switch unanswered")]
    ModeUnanswered,
}

/// Whether an agent's startup message reports a missing login.
pub fn is_authentication_failure(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("authentication required")
}

/// The structured detail plus a formatted summary the supervisor mirrors into
/// `Event::AgentStartupError { message, .. }` for callers that read only that.
#[derive(Debug)]
pub struct IncompatibleAgentError {
    pub detail: crate::acp::state::StartupErrorDetail,
    pub message: String,
}

impl std::fmt::Display for IncompatibleAgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl AcpError {
    /// The cause the startup error of this failed launch carries, if aoe diagnosed one.
    pub fn startup_cause(&self) -> Option<crate::acp::state::StartupCause> {
        use crate::acp::state::StartupCause;
        Some(match self {
            AcpError::AuthRequired(_) => StartupCause::AuthRequired,
            AcpError::AgentCliMissing { agent, .. } => StartupCause::AgentCliMissing {
                agent: agent.clone(),
            },
            AcpError::AdapterUnavailable {
                adapter,
                reason,
                repair,
                ..
            } => StartupCause::AdapterUnavailable {
                adapter: adapter.clone(),
                reason: *reason,
                repair: repair.clone(),
            },
            AcpError::AdapterSetup {
                adapter, repair, ..
            } => StartupCause::AdapterSetupFailed {
                adapter: adapter.clone(),
                repair: Some(repair.clone()),
            },
            _ => return None,
        })
    }

    /// POSIX returns ENOENT for both "binary not on PATH" and "cwd is gone",
    /// so only a stat can tell them apart; it runs on the ENOENT branch alone.
    /// The supervisor pre-flights `cwd.exists()`, but the directory can vanish
    /// between that and exec, which would land the UI on the wrong banner
    /// (#1089).
    pub fn classify_spawn_error(
        err: std::io::Error,
        cwd: &std::path::Path,
        spawn_command: &str,
    ) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound && !cwd.exists() {
            return AcpError::ProjectPathMissing {
                path: cwd.to_path_buf(),
            };
        }
        AcpError::Spawn(format!("{err} (command `{spawn_command}`)"))
    }

    /// Why a bare adapter name could not launch.
    /// `AOE_ACP_NODE` names a Node too old for `adapter`; only changing it helps.
    pub(super) fn node_override_too_old(adapter: &str) -> Self {
        AcpError::AdapterUnavailable {
            adapter: adapter.to_string(),
            reason: crate::acp::state::AdapterUnavailable::NodeOverrideTooOld,
            repair: None,
            message: format!(
                "`{adapter}` needs Node {}.{} or newer, and AOE_ACP_NODE doesn't point at one. \
                 Update or unset it, then retry",
                crate::acp::node::MIN_NODE_MAJOR,
                crate::acp::node::MIN_NODE_MINOR
            ),
        }
    }

    pub(super) fn unresolved_adapter_spawn_error(
        err: &std::io::Error,
        config: &super::SpawnConfig,
        reason: &super::resolve_command::Unresolved,
    ) -> Self {
        use super::resolve_command::Unresolved;
        use crate::acp::adapters::AdapterRef;
        use crate::acp::state::AdapterUnavailable as Why;
        let command = config.spec.command.as_str();
        let adapter = config.spec.adapter_ref();
        let repair = adapter.as_ref().map_or_else(
            || format!("aoe acp doctor --fix --adapter {command}"),
            AdapterRef::install_command,
        );
        let unavailable = |reason: Why, message: String| AcpError::AdapterUnavailable {
            adapter: command.to_string(),
            reason,
            repair: matches!(reason, Why::AutoInstallOff | Why::NodeTooOld).then(|| repair.clone()),
            message,
        };
        match reason {
            Unresolved::NotBare | Unresolved::NotFound => {
                Self::missing_binary_spawn_error(err, command, configured_path_source(config))
            }
            // doctor never replaces an AOE_ACP_NODE override, so name that first.
            Unresolved::NodeTooOld if node_overridden() => Self::node_override_too_old(command),
            Unresolved::NodeTooOld => unavailable(
                Why::NodeTooOld,
                format!(
                    "`{command}` needs Node {}.{} or newer. Run {repair}, which downloads it",
                    crate::acp::node::MIN_NODE_MAJOR,
                    crate::acp::node::MIN_NODE_MINOR
                ),
            ),
            Unresolved::NotInstalled => match crate::acp::adapters::prebuilt_dir() {
                Some(dir) if !matches!(adapter, Some(AdapterRef::Plugin(_))) => unavailable(
                    Why::NotInAdaptersDir,
                    format!(
                        "`{command}` isn't in AOE_ACP_ADAPTERS_DIR ({})",
                        dir.display()
                    ),
                ),
                _ => match adapter.as_ref().and_then(AdapterRef::unapproved) {
                    // doctor cannot approve a plugin, so no doctor hint for this case.
                    Some(message) => unavailable(Why::Unknown, message),
                    None => unavailable(Why::AutoInstallOff, {
                        let label = adapter.as_ref().map_or_else(
                            || format!("aoe's copy of `{command}`"),
                            AdapterRef::copy_label,
                        );
                        format!(
                            "{label} isn't installed, and acp.auto_install_adapters is off. \
                                 Install it with: {repair}"
                        )
                    }),
                },
            },
        }
    }

    /// Appends the exact install command for a known ACP adapter so the web
    /// banner shows a copyable line instead of a guess (#2109). A configured
    /// PATH replaces the daemon's for the agent, so the advice names it.
    fn missing_binary_spawn_error(
        err: &std::io::Error,
        command: &str,
        configured_path: Option<&str>,
    ) -> Self {
        let hint = crate::acp::install_hints::install_hint_for(command)
            .map(|cmd| format!(". Install with: {cmd}"))
            .unwrap_or_default();
        let place = match configured_path {
            Some(source) => format!(
                "on the PATH {source} sets for the agent, which replaces the daemon's; \
                 add the directory that holds it to that PATH, or install it there"
            ),
            None => format!(
                "on the daemon's PATH or in any known node-manager bin dir; install it \
                 where the daemon can see it, or restart `aoe serve` from a shell where \
                 `which {command}` resolves"
            ),
        };
        AcpError::Spawn(format!(
            "{err} (binary `{command}` not found {place}){hint}"
        ))
    }
}

/// What set the PATH the agent is launched with, when it isn't the daemon's:
/// the configured `environment`, or a `before_session` hook overlaying it.
pub(super) fn node_overridden() -> bool {
    std::env::var_os("AOE_ACP_NODE").is_some_and(|v| !v.is_empty())
}

fn configured_path_source(config: &super::SpawnConfig) -> Option<&'static str> {
    fn last_path<'a>(
        pairs: impl DoubleEndedIterator<Item = &'a (String, String)>,
    ) -> Option<&'a String> {
        pairs
            .rev()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
    }
    let effective = last_path(
        config
            .host_environment
            .iter()
            .chain(&config.provider_routing),
    )?;
    Some(
        if last_path(config.base_host_environment.iter()) == Some(effective) {
            "`environment`"
        } else {
            "a `before_session` hook"
        },
    )
}

/// Build a crate error for a control handshake failure.
pub(super) fn acp_internal_error(message: String) -> agent_client_protocol::Error {
    let mut err = agent_client_protocol::Error::internal_error();
    err.message = message;
    err
}

/// `message` is primary; only a direct string `data.details` supplements it.
/// The allowlist is a diagnostic convention, not arbitrary-secret detection.
pub(super) fn public_error_message(error: &agent_client_protocol::Error) -> String {
    let details = error
        .data
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .and_then(|data| data.get("details"))
        .and_then(serde_json::Value::as_str);
    public_error_text(&error.message, details)
}

pub(super) fn public_error_text(message: &str, details: Option<&str>) -> String {
    const CAP: usize = 2048;
    const LABEL: &str = "\nDetails: ";
    const ELLIPSIS: &str = "...";
    let mut primary = crate::logging::redact(&super::spawn::scrub_stderr_secrets(message));
    if primary.len() > CAP {
        return super::delete::truncate_for_log(&primary, CAP - ELLIPSIS.len());
    }
    let remaining = CAP - primary.len();
    if remaining <= LABEL.len() + ELLIPSIS.len() {
        return primary;
    }
    let Some(details) = details.filter(|details| !details.trim().is_empty()) else {
        return primary;
    };
    let details = crate::logging::redact(&super::spawn::scrub_stderr_secrets(details));
    let budget = remaining - LABEL.len();
    let truncated = details.len() > budget;
    let mut end = if truncated {
        budget - ELLIPSIS.len()
    } else {
        details.len()
    };
    while !details.is_char_boundary(end) {
        end -= 1;
    }
    let extra = LABEL.len() + end + if truncated { ELLIPSIS.len() } else { 0 };
    primary.reserve_exact(extra);
    primary.push_str(LABEL);
    primary.push_str(&details[..end]);
    if truncated {
        primary.push_str(ELLIPSIS);
    }
    primary
}

pub(super) fn prompt_runtime_error(
    error: &agent_client_protocol::Error,
    source: crate::session::ErrorEvidenceSource,
) -> crate::acp::state::Event {
    use crate::session::{ErrorBlockingScope, ErrorOperation, OperationErrorEvidence};
    let mut evidence = OperationErrorEvidence::new(source, ErrorOperation::Prompt);
    evidence.blocking_scope = Some(ErrorBlockingScope::Operation);
    evidence.reported_code = Some(i32::from(error.code));
    crate::acp::state::Event::PromptRuntimeError {
        message: public_error_message(error),
        evidence: Some(evidence),
        native_subject: None,
    }
}

pub(super) fn acp_error_from_value(error: serde_json::Value) -> agent_client_protocol::Error {
    serde_json::from_value(error).unwrap_or_else(|cause| {
        tracing::warn!(target: "acp.protocol", ?cause, "invalid runner error envelope");
        acp_internal_error("runner returned an invalid error envelope".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin agent may share a bundled adapter's binary name; the message and the hint
    /// clients show still select the plugin's copy, not core's.
    #[test]
    #[serial_test::serial]
    fn a_same_name_plugin_adapter_keeps_its_qualified_repair_command() {
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let mut config = super::super::test_helpers::env_test_spawn_config(std::env::temp_dir());
        config.spec.command = "claude-agent-acp".into();
        config.spec.plugin_adapter = Some(crate::acp::adapters::PluginAdapter {
            plugin_id: "acme".into(),
            plugin_dir: "/nonexistent".into(),
            agent_id: "claude-agent-acp".into(),
            binary: "claude-agent-acp".into(),
            args: Vec::new(),
            upstream_package: "@acme/claude-agent-acp".into(),
            upstream_pin: "1.0.0".into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: Some("granted".into()),
        });
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let error = AcpError::unresolved_adapter_spawn_error(
            &missing,
            &config,
            &super::super::Unresolved::NotInstalled,
        );
        let qualified = "aoe acp doctor --fix --adapter acme:claude-agent-acp";
        assert!(error.to_string().contains(qualified), "{error}");
        let AcpError::AdapterUnavailable {
            adapter,
            reason,
            repair,
            ..
        } = error
        else {
            panic!("{error}");
        };
        let cause = crate::acp::state::StartupCause::AdapterUnavailable {
            adapter,
            reason,
            repair,
        };
        let hint = cause.hint().unwrap();
        assert_eq!(hint, format!("Run `{qualified}`, then Retry"));
    }
    #[test]
    fn public_prompt_error_keeps_primary_and_direct_human_cause_without_data_authority() {
        use crate::session::{ErrorBlockingScope, ErrorEvidenceSource, RuntimeEvidence};
        let primary = "Internal error";
        let details = "The native binary exited before session creation";
        let error = agent_client_protocol::Error::new(-32603, primary).data(serde_json::json!({
            "details": details,
            "kind": "provider_error",
            "retryable": true,
            "privateTokenMarker": "must-not-leak",
            "nested": {"details": "private-nested-cause"},
        }));
        let event = prompt_runtime_error(&error, ErrorEvidenceSource::LocalPromptResult);
        let public = serde_json::to_string(&event).unwrap();
        assert!(!public.contains("privateTokenMarker"));
        assert!(!public.contains("must-not-leak"));
        assert!(!public.contains("private-nested-cause"));
        assert!(!public.contains("provider_error"));
        let crate::acp::state::Event::PromptRuntimeError {
            message,
            evidence: Some(evidence),
            native_subject: None,
            ..
        } = event
        else {
            panic!("a prompt failure retains its diagnostic and bounded evidence");
        };
        assert!(message.starts_with(primary));
        assert!(message.find(details).unwrap() > primary.len());
        assert_eq!(evidence.runtime, RuntimeEvidence::Unknown);
        assert_eq!(evidence.origin, None);
        assert_eq!(evidence.retryable, None);
        assert_eq!(evidence.reported_code, Some(-32603));
        assert_eq!(evidence.blocking_scope, Some(ErrorBlockingScope::Operation));
    }

    #[test]
    fn public_prompt_error_does_not_dump_unapproved_data_shapes() {
        for data in [
            serde_json::json!("privateTokenMarker"),
            serde_json::json!(["privateTokenMarker"]),
            serde_json::json!(null),
            serde_json::json!({"details": null}),
            serde_json::json!({"details": 123}),
            serde_json::json!({"details": true}),
            serde_json::json!({"details": ["privateTokenMarker"]}),
            serde_json::json!({"details": {"message": "privateTokenMarker"}}),
            serde_json::json!({"nested": {"details": "privateTokenMarker"}}),
            serde_json::json!({"message": "privateTokenMarker", "other": "privateTokenMarker"}),
        ] {
            let error = agent_client_protocol::Error::new(-32603, "primary diagnostic").data(data);
            let event = prompt_runtime_error(
                &error,
                crate::session::ErrorEvidenceSource::LocalPromptResult,
            );
            let public = serde_json::to_string(&event).unwrap();
            assert!(!public.contains("privateTokenMarker"));
            let crate::acp::state::Event::PromptRuntimeError { message, .. } = event else {
                unreachable!()
            };
            assert_eq!(message, error.message);
        }
    }

    #[test]
    fn public_prompt_error_scrubs_both_texts_and_caps_the_combined_utf8_diagnostic() {
        let primary_secret = "sk-ant-abcdefghijklmnop1234567890";
        let details_secret = "ghp_abcdefghijklmnop1234567890";
        let error = agent_client_protocol::Error::new(
            -32603,
            format!("primary {primary_secret}; password=fixturePrimaryPass"),
        )
        .data(serde_json::json!({
            "details": format!("cause {details_secret}; password='fixtureDetailPass' https://fakeUser:fakePass@example.invalid/route"),
            "privateTokenMarker": "hidden"
        }));
        let public = serde_json::to_string(&prompt_runtime_error(
            &error,
            crate::session::ErrorEvidenceSource::LocalPromptResult,
        ))
        .unwrap();
        assert!(!public.contains(primary_secret));
        assert!(!public.contains(details_secret));
        for secret in [
            "privateTokenMarker",
            "fixturePrimaryPass",
            "fixtureDetailPass",
            "fakeUser",
            "fakePass",
        ] {
            assert!(!public.contains(secret));
        }
        assert!(public.contains("primary") && public.contains("cause"));
        assert!(public.contains("example.invalid/route"));
        for primary in [
            "short primary".to_owned(),
            "é".repeat(1014),
            "é".repeat(1024),
            "é".repeat(1025),
            "p".repeat(2049),
        ] {
            let details = format!("supplement {}", "☃".repeat(3000));
            let error = agent_client_protocol::Error::new(-32603, primary.clone())
                .data(serde_json::json!({"details": details}));
            let message = public_error_message(&error);
            assert!(
                message.len() <= 2048,
                "combined diagnostic exceeded the public byte budget"
            );
            if primary.len() <= 2048 {
                assert!(message.starts_with(&primary));
            } else {
                let prefix = message
                    .strip_suffix("...")
                    .expect("truncated primary is marked");
                assert!(primary.starts_with(prefix));
            }
            if primary.len() >= 2048 {
                assert!(
                    !message.contains("supplement"),
                    "a full primary leaves no supplement budget"
                );
            }
        }
    }
}
