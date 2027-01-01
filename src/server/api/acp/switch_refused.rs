//! The answers to a switch of agent or provider that did not go through. Every one is a JSON
//! `message` in plain words that starts with what became of the session.

use super::*;
use crate::daemon::ApiErrorCode;
use crate::server::api::sessions::{LifecycleTargetError, ResumeRefused};
use crate::session::{LifecycleOperation, LifecycleReservationError};

/// Where a failed switch left the session, by what was switched: agent or provider.
#[derive(Clone, Copy)]
pub(super) enum Left<'a> {
    /// On the one it had.
    On(&'a str),
    /// On the one with this id.
    MovedTo(&'a str, &'a str),
}

impl Left<'_> {
    fn what(&self) -> &str {
        match self {
            Self::On(what) | Self::MovedTo(what, _) => what,
        }
    }

    /// How to go on to the cause, and what the user does once it is gone.
    fn why(&self) -> (&str, &str) {
        match self {
            Self::On(_) => ("because", "switch again"),
            Self::MovedTo(..) => (
                "but its agent is not running, because",
                "restart the session",
            ),
        }
    }
}

impl std::fmt::Display for Left<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::On(what) => write!(f, "The session stays on its current {what}"),
            Self::MovedTo(_, id) => write!(f, "The session is now on {id}"),
        }
    }
}

/// The only failure the switch handlers can return, so none can answer in other words.
#[derive(Debug)]
pub(super) struct SwitchRefused(Response);

impl IntoResponse for SwitchRefused {
    fn into_response(self) -> Response {
        self.0
    }
}

impl SwitchRefused {
    pub(super) fn response(response: Response) -> Self {
        Self(response)
    }

    /// `why` continues the sentence that says where the session is.
    pub(super) fn new(
        left: Left<'_>,
        status: StatusCode,
        code: &str,
        why: impl std::fmt::Display,
    ) -> Self {
        Self(crate::server::api::api_error(
            status,
            code,
            format!("{left}, {why}"),
        ))
    }

    /// [`Self::new`] with the code header native clients read.
    pub(super) fn coded(left: Left<'_>, code: ApiErrorCode, why: impl std::fmt::Display) -> Self {
        Self(crate::server::api::api_error_with_code_header(
            code,
            format!("{left}, {why}"),
        ))
    }

    /// The answer to an error that proves neither a cause nor a way out: only the step that
    /// failed, and the log, which gets both.
    pub(super) fn failed(
        id: &str,
        left: Left<'_>,
        status: StatusCode,
        code: &str,
        step: &str,
        error: impl std::fmt::Display,
    ) -> Self {
        let (_, again) = left.why();
        tracing::warn!(target: "acp.switch", session = %id, %error, "could not {step}; fix the cause, then {again}");
        let joint = match left {
            Left::On(_) => "because",
            Left::MovedTo(..) => "but",
        };
        let why =
            format!("{joint} AoE could not {step}. The Daemon log has the cause and what to do.");
        Self::new(left, status, code, why)
    }

    pub(super) fn gone() -> Self {
        Self(crate::server::api::api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "The session no longer exists, so nothing was switched.",
        ))
    }

    pub(super) fn already_on(code: &str, picked: &str) -> Self {
        Self(crate::server::api::api_error(
            StatusCode::BAD_REQUEST,
            code,
            format!("The session is already on {picked}, so there is nothing to switch."),
        ))
    }

    pub(super) fn changed(what: &str) -> Self {
        Self(crate::server::api::api_error(
            StatusCode::CONFLICT,
            "switch_interrupted",
            format!(
                "The session changed while it was being switched. Check which {what} it is on, \
                 then switch again if you still need to."
            ),
        ))
    }

    pub(super) fn invalid_body(
        what: &str,
        error: &axum::extract::rejection::JsonRejection,
    ) -> Self {
        Self::new(
            Left::On(what),
            error.status(),
            "invalid_body",
            format!(
                "because AoE could not read the request. Details: {}",
                error.body_text()
            ),
        )
    }

    pub(super) fn not_structured(left: Left<'_>) -> Self {
        let why = "because it is in the terminal view. Switch it to the structured view first.";
        Self::new(left, StatusCode::CONFLICT, "not_structured", why)
    }

    /// The refusal of a session that is not sandboxed while the global config requires it.
    pub(super) fn sandbox_policy(id: &str, left: Left<'_>, error: &anyhow::Error) -> Self {
        Self::typed(id, left, error).unwrap_or_else(|| {
            Self::failed(
                id,
                left,
                StatusCode::INTERNAL_SERVER_ERROR,
                "load_failed",
                "read the global config, which may require a sandbox",
                format_args!("{error:#}"),
            )
        })
    }

    fn store_unavailable(id: &str, left: Left<'_>, error: impl std::fmt::Display) -> Self {
        Self::failed(
            id,
            left,
            StatusCode::SERVICE_UNAVAILABLE,
            "native_store_unavailable",
            "read or save its session data",
            error,
        )
    }

    fn restarting(left: Left<'_>) -> Self {
        let why = "because it is restarting. Switch again once it is running.";
        Self::new(left, StatusCode::CONFLICT, "restart_in_progress", why)
    }

    pub(super) fn blocked(left: Left<'_>, blocked: crate::session::StartBlocked) -> Self {
        let (why, again) = left.why();
        let (code, state) = match blocked {
            crate::session::StartBlocked::Archived => (
                ApiErrorCode::SessionArchived,
                "it is archived. Unarchive it",
            ),
            crate::session::StartBlocked::Trashed => (
                ApiErrorCode::SessionTrashed,
                "it is in the trash. Restore it",
            ),
        };
        Self::coded(left, code, format!("{why} {state}, then {again}."))
    }

    pub(super) fn sandbox_cleanup(
        left: Left<'_>,
        blocked: crate::session::SandboxCleanupBlocked,
    ) -> Self {
        Self::coded(left, blocked.code(), blocked.to_string())
    }

    /// The answer to an error that has one of its own, wherever in a switch it comes up.
    pub(super) fn typed(id: &str, left: Left<'_>, error: &anyhow::Error) -> Option<Self> {
        use crate::session::{
            BeforeStartHookError, SandboxLoginRequired, SandboxLoginUnsupported, StartBlocked,
        };
        let (why, again) = left.why();
        if let Some(blocked) = error.downcast_ref::<crate::session::SandboxCleanupBlocked>() {
            return Some(Self::sandbox_cleanup(left, *blocked));
        }
        if let Some(blocked) = error.downcast_ref::<StartBlocked>() {
            return Some(Self::blocked(left, *blocked));
        }
        if error.is::<crate::session::config::SandboxRequired>() {
            return Some(Self::coded(
                left,
                ApiErrorCode::SandboxRequired,
                format!(
                    "{why} `sandbox.required` is on in the global config and this session runs \
                     outside a sandbox. Create a sandboxed session, or turn the setting off, then \
                     {again}."
                ),
            ));
        }
        if let Some(login) = error.downcast_ref::<SandboxLoginRequired>() {
            let mut body = crate::server::api::sandbox_login_required_body(login);
            body["message"] = format!(
                "{left}, {why} the sandbox login for {} is missing. Run `{}`, then {again}.",
                login.tool,
                login.login_command()
            )
            .into();
            return Some(Self((StatusCode::CONFLICT, Json(body)).into_response()));
        }
        if error.is::<SandboxLoginUnsupported>() {
            return Some(Self::new(
                left,
                StatusCode::CONFLICT,
                SandboxLoginUnsupported::CODE,
                format!(
                    "{why} Apple Container does not support \
                     `sandbox.shared_credential = \"separate_login\"`. Set it to `host_seed`, or \
                     use Docker or Podman, then {again}."
                ),
            ));
        }
        if let Some(hook) = error.downcast_ref::<BeforeStartHookError>() {
            let next = match hook {
                BeforeStartHookError::Busy => format!("When it has finished, {again}."),
                _ => format!("Fix the hook, then {again}."),
            };
            return Some(Self::new(
                left,
                StatusCode::BAD_GATEWAY,
                "before_start_hook_failed",
                format!("{why} {hook}. {next}"),
            ));
        }
        if error.is::<crate::session::SessionGone>() {
            return Some(Self::gone());
        }
        match error.downcast_ref::<LifecycleReservationError>() {
            Some(LifecycleReservationError::Busy(LifecycleOperation::Trash)) => {
                return Some(Self::coded(
                    left,
                    ApiErrorCode::TrashIncomplete,
                    format!(
                        "{why} it is being moved to the trash. If that was interrupted, move it \
                         to the trash again."
                    ),
                ))
            }
            Some(LifecycleReservationError::Busy(_)) => return Some(Self::busy(left)),
            Some(_) => return Some(Self::changed(left.what())),
            None => {}
        }
        error
            .is::<crate::session::NativeStoreUnavailable>()
            .then(|| Self::store_unavailable(id, left, format_args!("{error:#}")))
    }

    fn busy(left: Left<'_>) -> Self {
        let (why, again) = left.why();
        Self::coded(
            left,
            ApiErrorCode::LifecycleLocked,
            format!("{why} another operation on it is running. When that has finished, {again}."),
        )
    }

    /// The answer to a switch that AoE could not save or finish.
    pub(super) fn unfinished(id: &str, left: Left<'_>, error: &anyhow::Error) -> Self {
        Self::typed(id, left, error).unwrap_or_else(|| {
            Self::failed(
                id,
                left,
                StatusCode::INTERNAL_SERVER_ERROR,
                "switch_unfinished",
                "finish the switch",
                format_args!("{error:#}"),
            )
        })
    }

    /// The answer to a switch that failed before the new agent or provider ran and was undone.
    pub(super) fn undone(id: &str, what: &str, error: &anyhow::Error) -> Self {
        if let Some(refused) = Self::typed(id, Left::On(what), error) {
            return refused;
        }
        tracing::warn!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"), "the sandbox container stopped a switch");
        Self(crate::server::api::api_error_with_code_header(
            ApiErrorCode::StartFailed,
            crate::server::api::switch_undone_text(id, what, error),
        ))
    }

    /// The answer to a switch of a stopped session that could not be woken for it.
    pub(super) fn not_woken(id: &str, what: &str, refused: &ResumeRefused) -> Self {
        let left = Left::On(what);
        let error = match refused {
            ResumeRefused::StillStopping(error) => {
                return Self::not_stopped(id, left, "teardown_pending", error)
            }
            ResumeRefused::Failed(error) => error,
        };
        match error.downcast_ref::<LifecycleTargetError>() {
            Some(LifecycleTargetError::Busy) => return Self::busy(left),
            Some(LifecycleTargetError::NotStructured) => return Self::not_structured(left),
            _ => {}
        }
        if error.is::<crate::process::worker_registry::StopSuperseded>() {
            return Self::changed(what);
        }
        if let Some(refused) = Self::typed(id, left, error) {
            return refused;
        }
        let code = match error.is::<crate::session::SessionCommitApplied>() {
            true => "outcome_unconfirmed",
            false => "switch_unfinished",
        };
        Self::failed(
            id,
            left,
            StatusCode::SERVICE_UNAVAILABLE,
            code,
            "wake it for the switch",
            format_args!("{error:#}"),
        )
    }

    /// The answer to a switch whose old agent did not stop.
    pub(super) fn not_stopped(
        id: &str,
        left: Left<'_>,
        code: &str,
        error: &SupervisorError,
    ) -> Self {
        if !matches!(error, SupervisorError::TeardownPending(_)) {
            let step = "stop its agent for the switch";
            return Self::failed(id, left, StatusCode::CONFLICT, code, step, error);
        }
        tracing::warn!(target: "acp.switch", session = %id, %error, "the agent did not stop in time for a switch");
        let why = "because its agent is still stopping. Switch again once it has stopped.";
        Self::new(left, StatusCode::CONFLICT, code, why)
    }

    /// The answer to a switch whose new agent, or whose agent on the new provider, did not
    /// start. The session keeps the one it had.
    pub(super) fn start_failed(id: &str, what: &str, error: &SupervisorError) -> Self {
        use SupervisorError::*;
        let left = Left::On(what);
        let provider = what == "provider";
        let why = match error {
            Blocked(blocked) => return Self::blocked(left, *blocked),
            SandboxCleanupBlocked(blocked) => return Self::sandbox_cleanup(left, *blocked),
            SandboxRequired(required) => {
                return Self::sandbox_policy(id, left, &(*required).into())
            }
            SessionGone(_) | UnknownSession(_) => return Self::gone(),
            NativeStoreUnavailable => return Self::store_unavailable(id, left, error),
            RestartInProgress(_) => return Self::restarting(left),
            Acp(AcpError::RateLimited(_)) => {
                "because the new one has reached its usage limit. Switch again once the limit \
                 resets."
            }
            CapacityFull { .. } => {
                "because too many agents are running. Stop another session, then switch again."
            }
            Acp(AcpError::AuthRequired(_)) if provider => {
                "because its agent has no login on the new one. Set the provider's credentials \
                 where the Daemon runs, then switch again."
            }
            Acp(AcpError::AuthRequired(_)) => {
                "because the new one is not signed in. Sign in to it, then switch again."
            }
            Acp(AcpError::SessionTimedOut) => {
                tracing::warn!(target: "acp.switch", session = %id, "the agent of a switch opened no conversation in time");
                let slow = match provider {
                    true => "its agent took too long to open the conversation on the new one",
                    false => "the new one took too long to open a conversation",
                };
                return Self::new(
                    left,
                    StatusCode::GATEWAY_TIMEOUT,
                    ApiErrorCode::StartFailed.as_str(),
                    format!("because {slow}. You can switch again."),
                );
            }
            _ if provider => "because its agent could not start on the new one.",
            _ => "because the new one could not start.",
        };
        let code = match error {
            Acp(AcpError::RateLimited(_)) => crate::server::api::sessions::AGENT_RATE_LIMITED,
            _ => ApiErrorCode::StartFailed.as_str(),
        };
        let status = supervisor_error_response("switch", error).status();
        let detail = match error {
            Acp(cause) => Some(cause.to_string()),
            CapacityFull { .. }
            | InvalidAgentCommand(_)
            | UnknownAgent(_)
            | AgentRetired(_)
            | AgentNotAllowed(_) => Some(error.to_string()),
            _ => None,
        };
        // A cause that names the id is about AoE's own files, such as an unreadable worker record.
        let Some(detail) = detail.filter(|detail| !detail.contains(id)) else {
            let step = match provider {
                true => "start its agent on the new one",
                false => "start the new one",
            };
            return Self::failed(id, left, status, code, step, error);
        };
        tracing::warn!(target: "acp.switch", session = %id, %error, "the agent of a switch did not start");
        Self::new(left, status, code, format!("{why} Details: {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn message(refused: SwitchRefused) -> String {
        let body = axum::body::to_bytes(refused.0.into_body(), usize::MAX).await;
        let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
        body["message"].as_str().unwrap().to_owned()
    }

    /// Once the provider is saved, no failure may say that the session kept its old one.
    #[tokio::test]
    async fn every_failure_says_where_the_session_is() {
        use crate::session::{BeforeStartHookError, StartBlocked};
        const ID: &str = "the-session-id";
        for (left, lead) in [
            (
                Left::On("agent"),
                "The session stays on its current agent, ",
            ),
            (
                Left::On("provider"),
                "The session stays on its current provider, ",
            ),
            (
                Left::MovedTo("provider", "vertex"),
                "The session is now on vertex, but ",
            ),
        ] {
            let errors: [anyhow::Error; 9] = [
                StartBlocked::Archived.into(),
                StartBlocked::Trashed.into(),
                crate::session::config::SandboxRequired.into(),
                crate::session::SandboxLoginUnsupported.into(),
                BeforeStartHookError::Failed.into(),
                BeforeStartHookError::Busy.into(),
                LifecycleReservationError::Busy(LifecycleOperation::Launch).into(),
                crate::session::NativeStoreUnavailable.into(),
                anyhow::anyhow!("raw cause of {ID}"),
            ];
            let mut messages = Vec::new();
            for error in errors {
                messages.push(message(SwitchRefused::unfinished(ID, left, &error)).await);
            }
            use SupervisorError::*;
            if let Left::On(what) = left {
                for error in [
                    AlreadyRunning(ID.into()),
                    RestartInProgress(ID.into()),
                    SpawnCancelled(ID.into()),
                    PurgeInProgress(ID.into()),
                    TeardownPending(ID.into()),
                    EventStoreUnavailable(ID.into()),
                    NativeStoreUnavailable,
                    CapacityFull {
                        current: 1,
                        limit: 1,
                    },
                    Acp(AcpError::Spawn("no such binary".into())),
                    Acp(AcpError::AuthRequired("log in first".into())),
                    Acp(AcpError::Spawn(format!("unreadable, run recover {ID}"))),
                ] {
                    messages.push(message(SwitchRefused::start_failed(ID, what, &error)).await);
                }
                for refused in [
                    ResumeRefused::StillStopping(TeardownPending(ID.into())),
                    ResumeRefused::StillStopping(Acp(AcpError::Spawn(ID.into()))),
                    ResumeRefused::Failed(LifecycleTargetError::Busy.into()),
                    ResumeRefused::Failed(anyhow::anyhow!("raw cause of {ID}")),
                ] {
                    messages.push(message(SwitchRefused::not_woken(ID, what, &refused)).await);
                }
            }
            for message in messages {
                assert!(message.starts_with(lead), "{message}");
                assert!(!message.contains(ID), "{message}");
                // A failure left to the log names no way out of its own.
                let logged = message.contains("AoE could not");
                assert_eq!(logged, message.contains("The Daemon log has"), "{message}");
                assert!(!(logged && message.contains("again")), "{message}");
            }
        }
    }
}
