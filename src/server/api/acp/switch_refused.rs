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
                "but its agent did not start, because",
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
    fn coded(left: Left<'_>, code: ApiErrorCode, why: impl std::fmt::Display) -> Self {
        Self(crate::server::api::api_error_with_code_header(
            code,
            format!("{left}, {why}"),
        ))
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
    pub(super) fn sandbox_policy(left: Left<'_>, error: &anyhow::Error) -> Self {
        Self::typed(left, error).unwrap_or_else(|| {
            tracing::error!(target: "http.api", %error, "cannot read sandbox.required");
            Self::new(
                left,
                StatusCode::INTERNAL_SERVER_ERROR,
                "load_failed",
                "because AoE could not read the global config, which may require a sandbox. Fix \
                 the config file, then switch again.",
            )
        })
    }

    pub(super) fn store_unavailable(left: Left<'_>) -> Self {
        Self::store_failed(
            left,
            StatusCode::SERVICE_UNAVAILABLE,
            "native_store_unavailable",
        )
    }

    pub(super) fn store_failed(left: Left<'_>, status: StatusCode, code: &str) -> Self {
        let why = match left {
            Left::On(_) => {
                "because AoE cannot read or save its session data right now. Switch again in a \
                 moment. If it keeps failing, the Daemon log has the cause."
            }
            Left::MovedTo(..) => {
                "but AoE cannot read or save its session data right now. Restart the session in \
                 a moment. If it keeps failing, the Daemon log has the cause."
            }
        };
        Self::new(left, status, code, why)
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

    /// The answer to an error that has one of its own, wherever in a switch it comes up.
    pub(super) fn typed(left: Left<'_>, error: &anyhow::Error) -> Option<Self> {
        use crate::session::{
            BeforeStartHookError, SandboxLoginRequired, SandboxLoginUnsupported, StartBlocked,
        };
        let (why, again) = left.why();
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
            .then(|| Self::store_unavailable(left))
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
        if let Some(refused) = Self::typed(left, error) {
            return refused;
        }
        tracing::warn!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"), "could not finish a switch");
        let next = match left {
            Left::On(_) => "because AoE could not finish the switch. Switch again.",
            Left::MovedTo(..) => "but AoE could not finish the switch. Restart the session.",
        };
        Self::new(
            left,
            StatusCode::INTERNAL_SERVER_ERROR,
            "switch_unfinished",
            format!("{next} The Daemon log has the cause."),
        )
    }

    /// The answer to a switch that failed before the new agent or provider ran and was undone.
    pub(super) fn undone(id: &str, what: &str, error: &anyhow::Error) -> Self {
        if let Some(refused) = Self::typed(Left::On(what), error) {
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
            ResumeRefused::StillStopping => {
                return Self::new(
                    left,
                    StatusCode::CONFLICT,
                    "teardown_pending",
                    "because its agent is still stopping. Switch again in a moment.",
                )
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
        if let Some(refused) = Self::typed(left, error) {
            return refused;
        }
        tracing::warn!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"), "could not wake a session for a switch");
        let code = match error.is::<crate::session::SessionCommitApplied>() {
            true => "outcome_unconfirmed",
            false => "switch_unfinished",
        };
        Self::store_failed(left, StatusCode::SERVICE_UNAVAILABLE, code)
    }

    /// The answer to a switch whose new agent, or whose agent on the new provider, did not
    /// start.
    pub(super) fn start_failed(id: &str, left: Left<'_>, error: &SupervisorError) -> Self {
        use SupervisorError::*;
        let why = match (error, left) {
            (Blocked(blocked), _) => return Self::blocked(left, *blocked),
            (SandboxRequired(required), _) => {
                return Self::sandbox_policy(left, &(*required).into())
            }
            (SessionGone(_) | UnknownSession(_), _) => return Self::gone(),
            (NativeStoreUnavailable, _) => return Self::store_unavailable(left),
            (RestartInProgress(_), Left::On(_)) => return Self::restarting(left),
            (Acp(AcpError::RateLimited(_)), Left::On(_)) => {
                "because the new one has reached its usage limit. Switch again once the limit \
                 resets."
            }
            (Acp(AcpError::RateLimited(_)), Left::MovedTo(..)) => {
                "but its agent has reached the usage limit there. Restart the session once the \
                 limit resets, or switch to another provider."
            }
            (CapacityFull { .. }, Left::On(_)) => {
                "because too many agents are running. Stop another session, then switch again."
            }
            (CapacityFull { .. }, Left::MovedTo(..)) => {
                "but its agent did not start, because too many agents are running. Stop another \
                 session, then restart this one."
            }
            (
                Acp(_)
                | InvalidAgentCommand(_)
                | UnknownAgent(_)
                | AgentRetired(_)
                | AgentNotAllowed(_),
                Left::On(_),
            ) => {
                "because the new one could not start. Check that the new agent is installed and \
                 signed in, then switch again."
            }
            (
                Acp(_)
                | InvalidAgentCommand(_)
                | UnknownAgent(_)
                | AgentRetired(_)
                | AgentNotAllowed(_),
                Left::MovedTo(..),
            ) => {
                "but its agent could not start. Check that the provider's credentials are set \
                 where the Daemon runs, then restart the session, or switch to another provider."
            }
            (_, Left::On(_)) => "because the switch was interrupted. Switch again in a moment.",
            (_, Left::MovedTo(..)) => {
                "but its agent was not started. Restart the session, or switch to another \
                 provider."
            }
        };
        let code = match error {
            Acp(AcpError::RateLimited(_)) => crate::server::api::sessions::AGENT_RATE_LIMITED,
            _ => ApiErrorCode::StartFailed.as_str(),
        };
        let status = supervisor_error_response("switch", error).status();
        // The other causes name internals and the session's id.
        let detail = match error {
            Acp(cause) => cause.to_string(),
            CapacityFull { .. }
            | InvalidAgentCommand(_)
            | UnknownAgent(_)
            | AgentRetired(_)
            | AgentNotAllowed(_) => error.to_string(),
            _ => {
                tracing::warn!(target: "acp.switch", session = %id, %error, "a switch was interrupted");
                return Self::new(left, status, code, why);
            }
        };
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
            ] {
                messages.push(message(SwitchRefused::start_failed(ID, left, &error)).await);
            }
            if let Left::On(what) = left {
                for refused in [
                    ResumeRefused::StillStopping,
                    ResumeRefused::Failed(LifecycleTargetError::Busy.into()),
                    ResumeRefused::Failed(anyhow::anyhow!("raw cause of {ID}")),
                ] {
                    messages.push(message(SwitchRefused::not_woken(ID, what, &refused)).await);
                }
            }
            for message in messages {
                assert!(message.starts_with(lead), "{message}");
                assert!(!message.contains(ID), "{message}");
            }
        }
    }
}
