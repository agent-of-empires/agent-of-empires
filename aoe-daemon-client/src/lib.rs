//! Wire types and native HTTP client for the Agent of Empires Daemon.

mod endpoint;
mod error;
mod plugin_commands;
mod runtime;
pub mod runtime_read;
mod scope;
mod selector;
pub mod suggestions;
pub mod time;
pub mod transport;
mod values;
mod wire;

pub use endpoint::{DaemonEndpoint, Source};
pub use error::{
    ApiErrorCode, ManagedResumeCause, TerminalSwitchReason, ERROR_CODE_HEADER,
    MANAGED_RESUME_ARGUMENT_HEADER, MANAGED_RESUME_CAUSE_HEADER,
};
pub use plugin_commands::*;
pub use runtime::*;
pub use scope::SessionScope;
pub use selector::{lookup_session, SessionRef};
pub use values::*;
pub use wire::*;

#[cfg(unix)]
use transport::UnixTransport;

use std::fmt;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION, COOKIE};
use reqwest::{StatusCode, Url};
use thiserror::Error;

/// Shared budgets for server operations and the Clients waiting for them.
pub mod deadlines {
    use std::time::Duration;

    pub const SANDBOX_PREPARATION_WINDOW: Duration = Duration::from_secs(30 * 60);
    pub const RENAME_ONESHOT_TIMEOUT: Duration = Duration::from_secs(60);
    pub const RENAME_DEADLINE: Duration =
        Duration::from_secs(RENAME_ONESHOT_TIMEOUT.as_secs() + 15);
    pub const PURGE_DEADLINE: Duration = Duration::from_secs(600);
}

use deadlines::{PURGE_DEADLINE, RENAME_DEADLINE, SANDBOX_PREPARATION_WINDOW};
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
// An edit can serialize sandbox probes, a stop, removals on two runtimes, and a Git move.
const WORKTREE_EDIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const SANDBOX_REMOVED_NOTICE: &str = " The session's sandbox container had already been removed, including files it wrote outside its mounted folders. The next start creates a new container.";
const RECORDED_ASIDE_REMOVED_NOTICE: &str = " A sandbox container that had been set aside was removed, including files it held outside its mounted folders.";

/// A destroy hook may run for minutes per row, so the bulk purge outlives `DEFAULT_TIMEOUT`.
const EMPTY_TRASH_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAINTENANCE_PREVIEW_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_SUCCESS_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Client for the daemon's session REST API.
///
/// Clones share the underlying reqwest connection pool.
#[derive(Clone)]
pub struct DaemonClient {
    http: reqwest::Client,
    sessions_url: Url,
    credentials: Vec<(HeaderName, HeaderValue)>,
    #[cfg(unix)]
    unix: Option<UnixTransport>,
}

impl fmt::Debug for DaemonClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let authenticated = self.authenticated();
        let mut debug = f.debug_struct("DaemonClient");
        if authenticated {
            debug.field("sessions_url", &"<redacted>");
        } else {
            debug.field("sessions_url", &self.sessions_url);
        }
        debug.field("authenticated", &authenticated).finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorDetails {
    Default,
    SetBase,
    GuardedTerminalRestart,
    TerminalAttach,
    WorktreeEdit,
}

/// Failure from constructing or calling a [`DaemonClient`].
#[derive(Debug, Error)]
pub enum DaemonClientError {
    /// The supplied URL is not a usable HTTP daemon base URL.
    #[error("invalid daemon base URL: {reason}")]
    InvalidBaseUrl { reason: &'static str },
    #[error("invalid daemon request path segment")]
    InvalidPathSegment,
    /// The bearer token cannot be represented as an HTTP authorization header.
    #[error("invalid daemon bearer token")]
    InvalidBearerToken,
    #[error("invalid daemon session credential")]
    InvalidSessionCredential,
    #[error("daemon credentials require HTTPS or a loopback HTTP URL")]
    InsecureCredentialTransport,
    #[error("daemon Unix transport failed")]
    UnixTransport,
    #[error("daemon peer is not owned by the current user")]
    PeerIdentity,
    #[error("daemon request timed out; mutation outcome may be unknown")]
    Timeout,
    #[error("failed to build daemon HTTP client")]
    ClientBuild,
    #[error("daemon transport error")]
    Transport,
    /// Authenticated responses never reflect raw diagnostic bodies.
    #[error("{}", daemon_status_message(*status, *code, body))]
    Status {
        status: StatusCode,
        code: Option<ApiErrorCode>,
        body: String,
        truncated: bool,
    },
    /// Preparation failed after a mutation committed; retain this acknowledgment fence.
    #[error("{}", message.as_deref().unwrap_or_else(|| committed_failure_message(*code)))]
    Committed {
        cursor: RuntimeCursor,
        code: ApiErrorCode,
        message: Option<String>,
    },
    /// A successful response exceeded the bounded sessions-envelope limit.
    #[error("daemon response exceeded the {limit}-byte limit")]
    ResponseTooLarge { limit: usize },
    /// A successful response did not match the shared wire contract.
    #[error("failed to decode daemon response: {0}")]
    Decode(#[source] serde_json::Error),
    /// An authenticated daemon response did not match the wire contract.
    #[error("failed to decode authenticated daemon response")]
    AuthenticatedDecode,
    #[error("daemon mutation acknowledgment does not match this runtime")]
    InvalidMutationReceipt,
    #[error("The selected Daemon does not provide the runtime cursor required by this command. Upgrade the Daemon and run `aoe serve --restart` on its host.")]
    RuntimeCursorUnsupported,
    #[error("Daemon could not resolve the pin selector")]
    PinSelection(SessionLookupError),
    #[error("Daemon refused the diff-base update")]
    SetBaseRefused(SetBaseRefusal),
    #[error("Daemon could not resolve the diff-base selector")]
    SetBaseSelectionRefused(SessionLookupError),
}

fn committed_failure_message(code: ApiErrorCode) -> &'static str {
    if let Some(message) = code.sandbox_migration_message() {
        return message;
    }
    match code {
        ApiErrorCode::ManagedResumeRefused(cause) => cause.message(),
        ApiErrorCode::LaunchIndeterminate => {
            "Launch committed but readiness is unconfirmed; runtime preserved"
        }
        ApiErrorCode::StartFailed => "Session start failed; check the Daemon logs for the cause",
        ApiErrorCode::PurgeFailed => "Purge failed; apply its committed state before retrying",
        ApiErrorCode::ResumeFailed => {
            "Resume failed after start committed; the conversation is preserved for explicit retry"
        }
        _ => "Start committed but pane preparation failed; apply canonical state before retrying",
    }
}

fn rejection_message(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Refusal {
        message: String,
    }

    serde_json::from_str::<Refusal>(body)
        .ok()
        .map(|refusal| refusal.message)
}

fn consent_message(body: &str) -> Option<String> {
    rejection_message(body).filter(|message| {
        message
            .chars()
            .any(|ch| !ch.is_whitespace() && !ch.is_control())
    })
}

fn daemon_status_message(status: StatusCode, code: Option<ApiErrorCode>, body: &str) -> String {
    if matches!(body, SANDBOX_REMOVED_NOTICE | RECORDED_ASIDE_REMOVED_NOTICE) {
        let reason = match code {
            Some(ApiErrorCode::SandboxUnreachable) => {
                "AoE could not reach the runtime with the remaining sandbox container.".into()
            }
            None => format!("daemon returned HTTP {status}."),
            _ => daemon_status_message(status, code, ""),
        };
        let punctuation = if reason.ends_with('.') { "" } else { "." };
        return reason + punctuation + body;
    }
    if let Some(message) = code.and_then(ApiErrorCode::sandbox_migration_message) {
        return message.into();
    }
    match code {
        Some(ApiErrorCode::ReadOnly) => "Daemon is read-only; request refused".into(),
        Some(ApiErrorCode::LocalOwnerRequired) => "Run this command on the Daemon host through its local Unix socket.".into(),
        Some(ApiErrorCode::ResumeTargetRefused) => rejection_message(body)
            .unwrap_or_else(|| "Resume target refused; check the conversation ID and native store.".into()),
        Some(ApiErrorCode::ImportRefused) => rejection_message(body)
            .unwrap_or_else(|| "Session import refused; check the paths and import mode on the Daemon host.".into()),
        Some(ApiErrorCode::StaleTarget) => rejection_message(body)
            .unwrap_or_else(|| "The selection is stale; run a fresh preview or reselect the Session.".into()),
        Some(ApiErrorCode::MaintenanceUnavailable) => rejection_message(body)
            .unwrap_or_else(|| "Nothing was changed. Check Daemon health and logs before retrying.".into()),
        Some(ApiErrorCode::CleanupInventoryUnavailable) =>
            "The Daemon could not check the Session inventory; inspect Daemon health and try a fresh preview.".into(),
        Some(ApiErrorCode::CleanupPlanCapacity) =>
            "The Daemon has too many pending cleanup plans; try a fresh preview shortly.".into(),
        Some(ApiErrorCode::SessionRunning) =>
            "Stop the session before renaming its worktree directory or branch".into(),
        Some(ApiErrorCode::DuplicateSession) =>
            "A session already exists with the same title and path".into(),
        Some(ApiErrorCode::WorktreeTied) =>
            "Renaming is unified while Tie Worktree Directory to Session Name is on; rename the session instead".into(),
        Some(ApiErrorCode::WorktreeNotManaged) =>
            "This worktree is not managed by aoe; its workdir name cannot be edited".into(),
        Some(ApiErrorCode::WorktreeNameUnchanged) => "The workdir name is unchanged".into(),
        Some(ApiErrorCode::RenameBranchExists) =>
            "Target branch already exists. Choose a different branch name.".into(),
        Some(ApiErrorCode::RenameBranchShared) =>
            "Another session or Git checkout shares this branch. Resolve the shared checkout before renaming.".into(),
        Some(ApiErrorCode::RenameBranchInvalid) => "Provide an exact valid Git branch name.".into(),
        Some(ApiErrorCode::RenameBranchProtected) => "The default branch cannot be renamed as a task.".into(),
        Some(ApiErrorCode::RenameBranchNotManaged) => "Branch-only rename requires an AoE-managed worktree.".into(),
        Some(ApiErrorCode::RenameBranchNotTied) =>
            "--rename-branch requires an AoE-managed worktree tied to the session title. Use --branch to give an exact branch name.".into(),
        Some(ApiErrorCode::WorktreeEditConflict) if body.is_empty() =>
            "The worktree directory or branch conflicts with the requested edit".into(),
        Some(ApiErrorCode::PinNamespaceBusy) => "Profile namespace is busy; no pin change was made.".into(),
        Some(ApiErrorCode::RenameNotApplied) =>
            "The Daemon could not verify the rename prerequisites. No rename was applied.".into(),
        Some(ApiErrorCode::OutcomeUnconfirmed) => rejection_message(body)
            .unwrap_or_else(|| "The outcome is unconfirmed. Check canonical state before retrying.".into()),
        Some(ApiErrorCode::ManagedResumeRefused(cause)) => cause.message().into(),
        Some(ApiErrorCode::AgentHooksNotApproved) =>
            "Agent hook paths have not been approved; run `aoe hooks approve` on the Daemon host before launching".into(),
        Some(ApiErrorCode::LaunchIndeterminate) =>
            "Launch or readiness could not be verified. Check canonical state before retrying.".into(),
        Some(ApiErrorCode::RestoredShellCollision) =>
            "AoE cannot safely move the existing tmux pane. Inspect it before choosing Restart, which can discard work.".into(),
        Some(ApiErrorCode::SmartRenameSkipped) => {
            "Auto-name is unavailable for this session; check its repository and tool configuration"
                .into()
        }
        Some(ApiErrorCode::SmartRenameFailed) => {
            "Auto-name failed; the daemon could not obtain a title from the agent".into()
        }
        Some(ApiErrorCode::SmartRenameTimeout) => {
            "Auto-name timed out waiting for the agent".into()
        }
        Some(ApiErrorCode::ResumeFailed) => {
            "Resume failed; the conversation is preserved for explicit retry".into()
        }
        Some(ApiErrorCode::StartFailed) => rejection_message(body)
            .unwrap_or_else(|| committed_failure_message(ApiErrorCode::StartFailed).into()),
        Some(ApiErrorCode::SandboxLoginRequired) => rejection_message(body)
            .unwrap_or_else(|| "Sandbox login required; run `aoe sandbox login` on the Daemon host".into()),
        Some(ApiErrorCode::SandboxLoginUnsupported) => rejection_message(body)
            .unwrap_or_else(|| "Sandbox login is unsupported by this runtime; use host_seed or Docker/Podman".into()),
        Some(ApiErrorCode::SandboxRequired) => rejection_message(body)
            .unwrap_or_else(|| "`sandbox.required` is on, so the session cannot run outside a sandbox".into()),
        Some(ApiErrorCode::SandboxConfigUnreadable) => rejection_message(body)
            .unwrap_or_else(|| "The global config cannot be read, and it may require a sandbox".into()),
        Some(ApiErrorCode::BeforeStartHookFailed) => rejection_message(body)
            .unwrap_or_else(|| "The `host_hooks.before_start` hook failed; check the Daemon logs".into()),
        Some(ApiErrorCode::PluginTerminalFailed) => rejection_message(body)
            .unwrap_or_else(|| "The plugin's program did not start; check the Daemon logs".into()),
        Some(ApiErrorCode::PluginTerminalNotFound) => "No installed plugin has this page any more".into(),
        Some(ApiErrorCode::PluginLinkInvalid) => "This page can't open that link".into(),
        Some(ApiErrorCode::PluginInactive) => "The plugin is off or needs approval".into(),
        Some(ApiErrorCode::SessionNotRunning) => rejection_message(body)
            .unwrap_or_else(|| "The program in this pane is not running".into()),
        Some(ApiErrorCode::ContainerLeaveRequired) => consent_message(body).unwrap_or_else(|| {
            "The sandbox runtime did not answer. If you continue, the next start creates a new \
             container. The old container stays behind with the files written outside its mounted \
             folders. If it is still running, its programs can keep changing the session's folder."
                .into()
        }),
        Some(ApiErrorCode::ContainerRemovalRequired) => consent_message(body).unwrap_or_else(|| {
            "The session's folder can only move once AoE stops and removes its sandbox container. \
             That deletes the files the session wrote outside its mounted folders."
                .into()
        }),
        Some(ApiErrorCode::SandboxUnreachable) => rejection_message(body).unwrap_or_else(|| {
            "AoE could not reach the sandbox runtime this session uses, so nothing changed. Start it, then try again."
                .into()
        }),
        Some(ApiErrorCode::AttachProjectRefused) => rejection_message(body)
            .unwrap_or_else(|| "Project attachment refused; inspect the Daemon log".into()),
        Some(ApiErrorCode::AttachBranchExists) => rejection_message(body)
            .unwrap_or_else(|| "The branch already exists in the repo. Use --attach-existing-branch only if you intend to use that branch".into()),
        // The body names the path or branch when this client may read it.
        Some(ApiErrorCode::WorkingDirMissing) if body.is_empty() => {
            "A project or repository path does not exist where the Daemon runs".into()
        }
        Some(ApiErrorCode::BranchNotFound) if body.is_empty() => {
            "The worktree branch was not found".into()
        }
        Some(ApiErrorCode::WorkingDirMissing | ApiErrorCode::BranchNotFound) => body.into(),
        Some(ApiErrorCode::PurgeFailed) => "Session purge failed".into(),
        Some(ApiErrorCode::AccountSwapUnavailable) => "Account swap refused, nothing changed. The target must be another account (a tool with its own `agent_config_dir`) of the same agent, the session needs a recorded Claude conversation and a launch that can carry it, and a terminal session needs `auto_resume_on_restart` on for the target profile".into(),
        Some(ApiErrorCode::HostOnlyAgentInSandbox) => "That agent only runs on the host, without a sandbox or worktree; nothing changed".into(),
        Some(ApiErrorCode::HostOnlyAgentWorkerStopped) => "That agent only runs on the host, without a sandbox or worktree; the session's agent worker was stopped, restart the session to resume it".into(),
        Some(ApiErrorCode::LifecycleLocked) => {
            "Session is busy with another operation; nothing changed, retry when it finishes".into()
        }
        // The body is the refusal's own explanation, written for the person reading it.
        Some(ApiErrorCode::AgentExtensionRefused) if !body.is_empty() => {
            serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .and_then(|value| value.get("message")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| body.into())
        }
        Some(ApiErrorCode::AgentExtensionRefused) => {
            "The companion extension was refused; nothing changed".into()
        }
        Some(ApiErrorCode::AgentExtensionBusy) if !body.is_empty() => body.into(),
        Some(ApiErrorCode::AgentExtensionBusy) => {
            "Another plugin operation is running; inspect its outcome before retrying".into()
        }
        Some(ApiErrorCode::TrashIncomplete) => {
            "Trash is in progress or unfinished; if interrupted, retry `aoe rm <id>` before another lifecycle action".into()
        }
        Some(ApiErrorCode::LifecycleSuperseded) => {
            "Session changed after it was selected; it may be partly processed, refresh and check before retrying".into()
        }
        _ => format!("daemon returned HTTP {status}: {body}"),
    }
}

fn public_creation_failure(body: &str, local_owner: bool) -> String {
    #[derive(serde::Deserialize)]
    struct Failure {
        error: String,
        message: String,
        stage: Option<String>,
        reference: Option<String>,
    }
    let Ok(failure) = serde_json::from_str::<Failure>(body) else {
        return "Session creation failed; inspect the Daemon log".to_owned();
    };
    let public = matches!(
        failure.error.as_str(),
        "create_failed"
            | "internal"
            | "hook_failed"
            | "sandbox_unavailable"
            | "sandbox_image_pull_failed"
            | "sandbox_image_update_failed"
            | "working_dir_missing"
            | "branch_not_found"
            | "create_outcome_unknown"
            | "creation_cancelled"
            | "creation_trust_changed"
            | "agent_unavailable"
            | "default_agent_unresolved"
    );
    if !public && !local_owner {
        return "Session creation refused; inspect the Daemon log".to_owned();
    }
    let mut message = failure.message;
    if let Some(stage) = failure.stage {
        message.push_str(&format!(" [stage: {stage}]"));
    }
    if let Some(reference) = failure.reference {
        message.push_str(&format!(" [reference: {reference}]"));
    }
    message
}

impl DaemonClient {
    /// Build a client with a 15-second timeout and redirects disabled.
    ///
    /// Bearer authentication requires HTTPS except for loopback HTTP endpoints.
    pub fn new(base_url: &str, bearer_token: Option<&str>) -> Result<Self, DaemonClientError> {
        let credentials = authorization_header(bearer_token)?
            .map(|value| vec![(AUTHORIZATION, value)])
            .unwrap_or_default();
        Self::with_credentials(base_url, credentials)
    }

    /// Passphrase-login session: the `aoe_session` cookie pair plus the
    /// device-binding secret. Same transport rules as a bearer token.
    pub fn with_session(
        base_url: &str,
        cookie: &str,
        binding_secret: &str,
    ) -> Result<Self, DaemonClientError> {
        Self::with_session_and_bearer(base_url, cookie, binding_secret, None)
    }

    /// Offer a session and a bearer together when the Daemon's auth mode may have changed.
    pub fn with_session_and_bearer(
        base_url: &str,
        cookie: &str,
        binding_secret: &str,
        bearer_token: Option<&str>,
    ) -> Result<Self, DaemonClientError> {
        let mut credentials = vec![
            (COOKIE, sensitive_header(cookie)?),
            (
                HeaderName::from_static("x-aoe-device-binding"),
                sensitive_header(binding_secret)?,
            ),
        ];
        if let Some(authorization) = authorization_header(bearer_token)? {
            credentials.push((AUTHORIZATION, authorization));
        }
        Self::with_credentials(base_url, credentials)
    }

    fn with_credentials(
        base_url: &str,
        credentials: Vec<(HeaderName, HeaderValue)>,
    ) -> Result<Self, DaemonClientError> {
        let sessions_url = sessions_url(base_url)?;
        let http = native_http_client(&sessions_url, !credentials.is_empty())?;
        Ok(Self {
            http,
            sessions_url,
            credentials,
            #[cfg(unix)]
            unix: None,
        })
    }

    fn authenticated(&self) -> bool {
        !self.credentials.is_empty()
    }

    #[cfg(unix)]
    pub fn new_unix(unix: UnixTransport) -> Result<Self, DaemonClientError> {
        let mut client = Self::new("http://localhost", None)?;
        client.unix = Some(unix);
        Ok(client)
    }

    /// Fetch the sessions endpoint, optionally filtered by session state.
    pub async fn list_sessions(
        &self,
        state: Option<SessionScope>,
    ) -> Result<SessionsEnvelope, DaemonClientError> {
        let query = ListSessionsQuery { state };
        self.request_json(self.http.get(self.sessions_url.clone()).query(&query))
            .await
    }

    pub async fn runtime_info(&self) -> Result<RuntimeInfo, DaemonClientError> {
        self.runtime_info_with_peer(None).await
    }

    async fn runtime_info_with_peer(
        &self,
        expected_pid: Option<u32>,
    ) -> Result<RuntimeInfo, DaemonClientError> {
        let url = self
            .sessions_url
            .join("runtime")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json_with_peer(self.http.get(url), expected_pid)
            .await
    }

    pub async fn runtime_info_with_cursor(
        &self,
    ) -> Result<(RuntimeInfo, RuntimeCursor), DaemonClientError> {
        let url = self
            .sessions_url
            .join("runtime")
            .map_err(|_| DaemonClientError::Transport)?;
        let response = self.request_response(self.http.get(url)).await?;
        if !response.headers().contains_key(RUNTIME_EPOCH_HEADER)
            && !response.headers().contains_key(RUNTIME_REVISION_HEADER)
        {
            return Err(DaemonClientError::RuntimeCursorUnsupported);
        }
        let epoch = response
            .headers()
            .get(RUNTIME_EPOCH_HEADER)
            .and_then(|epoch| epoch.to_str().ok())
            .ok_or(DaemonClientError::InvalidMutationReceipt)?;
        let cursor = mutation_cursor(response.headers(), epoch)?;
        let info: RuntimeInfo = decode_json(response).await?;
        if info.epoch != cursor.epoch {
            return Err(DaemonClientError::InvalidMutationReceipt);
        }
        Ok((info, cursor))
    }

    /// Publish and read canonical state from the same Daemon epoch.
    pub async fn runtime_snapshot(
        &self,
        epoch: &str,
    ) -> Result<RuntimeSnapshot, DaemonClientError> {
        let url = self
            .sessions_url
            .join("runtime/snapshot")
            .map_err(|_| DaemonClientError::Transport)?;
        let snapshot: RuntimeSnapshot = self
            .request_json(self.http.get(url).header(RUNTIME_EPOCH_HEADER, epoch))
            .await?;
        if snapshot.cursor.epoch != epoch {
            return Err(DaemonClientError::InvalidMutationReceipt);
        }
        Ok(snapshot)
    }

    /// `GET /api/settings`: the served profile resolved over the machine-wide values.
    pub async fn settings(&self) -> Result<serde_json::Value, DaemonClientError> {
        let url = self
            .sessions_url
            .join("settings")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json(self.http.get(url)).await
    }

    /// `PATCH /api/settings`: the daemon routes each leaf to its owning layer.
    pub async fn patch_settings(&self, patch: &serde_json::Value) -> Result<(), DaemonClientError> {
        let url = self
            .sessions_url
            .join("settings")
            .map_err(|_| DaemonClientError::Transport)?;
        let mut response = self
            .request_response(self.http.patch(url).json(patch))
            .await?;
        discard_bounded_body(&mut response).await
    }

    /// Stage a machine-wide Web serving change on the verified Unix peer.
    #[cfg(unix)]
    pub async fn patch_serve_settings(
        &self,
        pid: u32,
        patch: &impl serde::Serialize,
    ) -> Result<String, DaemonClientError> {
        let url = self
            .sessions_url
            .join("settings/serve")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json_with_peer(self.http.patch(url).json(patch), Some(pid))
            .await
    }

    /// `POST /api/daemon/replaced-binary`
    pub async fn report_replaced_binary(
        &self,
        report: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self
            .sessions_url
            .join("daemon/replaced-binary")
            .map_err(|_| DaemonClientError::Transport)?;
        let mut response = self
            .request_response(self.http.post(url).json(report))
            .await?;
        discard_bounded_body(&mut response).await
    }

    /// The daemon's own default profile, which can differ from this client's config.
    pub async fn default_profile(&self) -> Result<String, DaemonClientError> {
        let url = self
            .sessions_url
            .join("profiles")
            .map_err(|_| DaemonClientError::Transport)?;
        let rows: Vec<ProfileRow> = self.request_json(self.http.get(url)).await?;
        default_of(rows).ok_or(DaemonClientError::Transport)
    }

    /// `GET /api/plugins/agent-extensions/offer`: the companion extension to offer a
    /// tool, or `None` when there is nothing to ask.
    pub async fn agent_extension_offer(
        &self,
        query: &AgentExtensionOfferQuery,
    ) -> Result<Option<AgentExtensionOffer>, DaemonClientError> {
        let url = self
            .sessions_url
            .join("plugins/agent-extensions/offer")
            .map_err(|_| DaemonClientError::Transport)?;
        let response: AgentExtensionOfferResponse =
            self.request_json(self.http.get(url).query(query)).await?;
        Ok(response.offer)
    }

    /// `POST /api/plugins/agent-extensions/decision`: record the answer and, for an
    /// install, write the files AoE owns.
    pub async fn decide_agent_extension(
        &self,
        body: &AgentExtensionDecision,
    ) -> Result<(), DaemonClientError> {
        let url = self
            .sessions_url
            .join("plugins/agent-extensions/decision")
            .map_err(|_| DaemonClientError::Transport)?;
        let mut response = self
            .request_response(self.http.post(url).json(body))
            .await?;
        discard_bounded_body(&mut response).await
    }

    /// `POST /api/plugins/{id}/pages/{page_id}/terminal`: start a page's terminal view, or find
    /// the running one.
    pub async fn open_plugin_page_terminal(
        &self,
        plugin_id: &str,
        page_id: &str,
        body: &PluginPageTerminalBody,
    ) -> Result<PluginPageTerminal, DaemonClientError> {
        let path = format!(
            "plugins/{}/pages/{}/terminal",
            transport::path_segment(plugin_id)?,
            transport::path_segment(page_id)?
        );
        let url = self
            .sessions_url
            .join(&path)
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json(self.http.post(url).json(body)).await
    }

    /// `GET /api/plugins/{id}/pages/{page_id}/search`: what the page's plugin finds for `text`.
    pub async fn search_plugin_page(
        &self,
        plugin_id: &str,
        page_id: &str,
        text: &str,
    ) -> Result<PluginSearchResults, DaemonClientError> {
        let path = format!(
            "plugins/{}/pages/{}/search",
            transport::path_segment(plugin_id)?,
            transport::path_segment(page_id)?
        );
        let url = self
            .sessions_url
            .join(&path)
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json(self.http.get(url).query(&[("q", text)]))
            .await
    }

    /// `POST /api/home-terminal`: start the home terminal's first shell, or find the running one.
    pub async fn open_home_terminal(
        &self,
        body: &HomeTerminalBody,
    ) -> Result<HomeTerminal, DaemonClientError> {
        let url = self
            .sessions_url
            .join("home-terminal")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json(self.http.post(url).json(body)).await
    }

    #[cfg(unix)]
    pub async fn runtime_info_for_peer(&self, pid: u32) -> Result<RuntimeInfo, DaemonClientError> {
        self.runtime_info_with_peer(Some(pid)).await
    }

    #[cfg(unix)]
    pub fn unix_path(&self) -> Option<&std::path::Path> {
        self.unix.as_ref().map(UnixTransport::path)
    }

    fn is_unix(&self) -> bool {
        #[cfg(unix)]
        {
            self.unix.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Advisory output only; absence never proves a create failed.
    pub async fn creation_progress(
        &self,
        key: &str,
    ) -> Result<wire::CreationOutput, DaemonClientError> {
        let url = format!(
            "{}/create-progress/{}",
            self.sessions_url,
            transport::path_segment(key)?
        );
        self.request_json(self.http.get(url)).await
    }

    /// Review executable repository configuration without provisioning or granting trust.
    pub async fn review_creation_trust(
        &self,
        body: &CreationTrustRequest,
        epoch: &str,
    ) -> Result<CreationTrustReview, DaemonClientError> {
        let url = format!("{}/creation-trust", self.sessions_url);
        self.request_json(
            self.http
                .post(url)
                .header(RUNTIME_EPOCH_HEADER, epoch)
                .json(body),
        )
        .await
    }

    /// Create a row; apply its receipt snapshot before selecting or attaching it.
    pub async fn create_session(
        &self,
        body: &CreateSessionBody,
        epoch: &str,
        origin: PromptOrigin,
    ) -> Result<MutationReceipt<SessionResponse>, DaemonClientError> {
        let mut request = self
            .http
            .post(self.sessions_url.clone())
            .timeout(Duration::from_secs(30 * 60))
            .json(body);
        if let Some(origin) = origin.as_header_value() {
            request = request.header(PromptOrigin::HEADER, origin);
        }
        self.request_mutation_with_outcome(request, epoch).await
    }

    /// Request deferred cancellation; the returned cursor confirms the daemon
    /// accepted the request, not that the rollback has finished.
    pub async fn cancel_creation(
        &self,
        session_id: &str,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = format!(
            "{}/{}/creation/cancel",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation(self.http.post(url), epoch).await
    }

    pub async fn terminal_attach_target(
        &self,
        query: &TerminalAttachQuery,
        epoch: &str,
    ) -> Result<TerminalAttachTarget, DaemonClientError> {
        let url = format!("{}/terminal-attach", self.sessions_url);
        let response = self
            .request_response_with_peer(
                self.http
                    .get(url)
                    .query(query)
                    .header(RUNTIME_EPOCH_HEADER, epoch),
                None,
                ErrorDetails::TerminalAttach,
            )
            .await?;
        validate_receipt_epoch(response.headers(), epoch)?;
        decode_json(response).await
    }

    /// Prepare the agent pane; apply the receipt snapshot before using its target.
    pub async fn ensure_agent(
        &self,
        session_id: &str,
        body: &StartSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<TerminalTarget>, DaemonClientError> {
        let url = format!(
            "{}/{}/ensure",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation_with_outcome(
            self.http
                .post(url)
                .json(body)
                .timeout(SANDBOX_PREPARATION_WINDOW),
            epoch,
        )
        .await
    }

    pub async fn ensure_terminal(
        &self,
        session_id: &str,
        index: u32,
        body: &StartSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<TerminalTarget>, DaemonClientError> {
        let url = format!(
            "{}/{}/terminal",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation_with_outcome(
            self.http.post(url).query(&[("index", index)]).json(body),
            epoch,
        )
        .await
    }

    pub async fn ensure_container_terminal(
        &self,
        session_id: &str,
        index: u32,
        body: &StartSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<TerminalTarget>, DaemonClientError> {
        let url = format!(
            "{}/{}/container-terminal",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation_with_outcome(
            self.http
                .post(url)
                .query(&[("index", index)])
                .json(body)
                .timeout(SANDBOX_PREPARATION_WINDOW),
            epoch,
        )
        .await
    }

    /// Ensure a daemon-configured foreground tool. Before using the target,
    /// apply its receipt snapshot and recheck the same-host interaction grant.
    pub async fn ensure_tool(
        &self,
        session_id: &str,
        body: &EnsureToolBody,
        epoch: &str,
    ) -> Result<MutationReceipt<TerminalTarget>, DaemonClientError> {
        let url = format!(
            "{}/{}/tools/ensure",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation_with_outcome(
            self.http
                .post(url)
                .json(body)
                .timeout(SANDBOX_PREPARATION_WINDOW),
            epoch,
        )
        .await
    }

    pub async fn restart_session(
        &self,
        session_id: &str,
        body: &RestartSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<RestartOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}/restart",
            self.sessions_url.as_str().trim_end_matches('/'),
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: RestartOutcome,
        }
        let details = if body.expected_terminal_profile.is_some() {
            ErrorDetails::GuardedTerminalRestart
        } else {
            ErrorDetails::Default
        };
        let response = self
            .request_response_with_peer(
                self.http
                    .post(url)
                    .json(body)
                    .header(RUNTIME_EPOCH_HEADER, epoch)
                    .timeout(SANDBOX_PREPARATION_WINDOW),
                None,
                details,
            )
            .await?;
        let cursor = mutation_cursor(response.headers(), epoch)?;
        let body: Body = decode_json(response).await?;
        Ok(MutationReceipt {
            cursor,
            outcome: body.outcome,
        })
    }

    pub async fn restart_all(
        &self,
        body: &RestartAllBody,
        epoch: &str,
    ) -> Result<MutationReceipt<RestartAllOutcome>, DaemonClientError> {
        let url = format!(
            "{}/restart-all",
            self.sessions_url.as_str().trim_end_matches('/')
        );
        self.request_mutation_with_outcome(
            self.http
                .post(url)
                .json(body)
                .timeout(SANDBOX_PREPARATION_WINDOW),
            epoch,
        )
        .await
    }

    /// Read the selected Daemon's live Session warning acknowledgements.
    pub async fn left_container_acknowledgements(
        &self,
        surface: LeftContainerSurface,
    ) -> Result<std::collections::HashMap<String, u64>, DaemonClientError> {
        let url = self
            .sessions_url
            .join("app-state/left-container-acknowledgements")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_json(self.http.get(url).query(&[("surface", surface)]))
            .await
    }

    /// Acknowledge one observed occurrence, preserving any newer acknowledgement.
    pub async fn acknowledge_left_container(
        &self,
        id: &str,
        surface: LeftContainerSurface,
        count: u64,
    ) -> Result<LeftContainerAcknowledgement, DaemonClientError> {
        let url = format!(
            "{}/{}/left-container-acknowledgement",
            self.sessions_url,
            transport::path_segment(id)?
        );
        self.request_json(
            self.http
                .post(url)
                .json(&LeftContainerAcknowledgementRequest { surface, count }),
        )
        .await
    }

    pub async fn set_pin_by_selector(
        &self,
        body: &UpdatePinBody,
        baseline: &RuntimeCursor,
    ) -> Result<PinOutcome, DaemonClientError> {
        let url = format!("{}/{PIN_BY_SELECTOR}/pin", self.sessions_url);
        let receipt: MutationReceipt<PinOutcome> = self
            .request_mutation_with_outcome(self.http.patch(url).json(body), &baseline.epoch)
            .await?;
        if receipt.cursor.revision <= baseline.revision {
            return Err(DaemonClientError::InvalidMutationReceipt);
        }
        Ok(receipt.outcome)
    }

    pub async fn select_set_base(
        &self,
        profile: &str,
        identifier: &str,
        repo: Option<&str>,
        baseline: &RuntimeCursor,
    ) -> Result<(RuntimeCursor, SetBaseSelection), DaemonClientError> {
        let mut url = self
            .sessions_url
            .join("runtime/set-base-selection")
            .map_err(|_| DaemonClientError::Transport)?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("profile", profile)
                .append_pair("identifier", identifier);
            if let Some(repo) = repo {
                query.append_pair("repo", repo);
            }
        }
        let response = self
            .request_response_with_peer(
                self.http
                    .get(url)
                    .header(RUNTIME_EPOCH_HEADER, &baseline.epoch),
                None,
                ErrorDetails::SetBase,
            )
            .await?;
        let cursor = mutation_cursor(response.headers(), &baseline.epoch)?;
        let selection: SetBaseSelection =
            decode_json_bounded(response, MAX_ERROR_BODY_BYTES).await?;
        if cursor.revision < baseline.revision
            || selection.session_id.is_empty()
            || selection.profile.is_empty()
            || (!profile.is_empty() && selection.profile != profile)
            || repo.is_some_and(|name| selection.repo.as_deref() != Some(name))
        {
            return Err(DaemonClientError::InvalidMutationReceipt);
        }
        Ok((cursor, selection))
    }

    pub async fn set_base(
        &self,
        session_id: &str,
        body: &SetBaseBody,
        baseline: &RuntimeCursor,
        observed_generation: u64,
    ) -> Result<SetBaseOutcome, DaemonClientError> {
        let url = format!(
            "{}/{}/diff-base",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        let response = self
            .request_response_with_peer(
                self.http
                    .post(url)
                    .json(body)
                    .header(RUNTIME_EPOCH_HEADER, &baseline.epoch),
                None,
                ErrorDetails::SetBase,
            )
            .await?;
        let cursor = mutation_cursor(response.headers(), &baseline.epoch)?;
        let outcome: SetBaseOutcome = decode_json(response).await?;
        if cursor.revision <= baseline.revision
            || outcome.session_id != session_id
            || outcome.base_branch != body.base_branch
            || outcome.repo != body.selected_repo
            || outcome.generation <= observed_generation
            || body
                .expected_generation
                .is_some_and(|generation| generation.checked_add(1) != Some(outcome.generation))
        {
            return Err(DaemonClientError::InvalidMutationReceipt);
        }
        Ok(outcome)
    }

    /// Returns only the cursor; row state is adopted from the runtime stream.
    pub async fn mutate_session(
        &self,
        session_id: &str,
        mutation: &SessionMutation,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        self.request_mutation(self.session_mutation_request(session_id, mutation)?, epoch)
            .await
    }

    pub async fn start_terminal_session(
        &self,
        session_id: &str,
        start: StartSessionBody,
        expected_profile: String,
        epoch: &str,
    ) -> Result<MutationReceipt<TerminalStartOutcome>, DaemonClientError> {
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: TerminalStartOutcome,
        }

        let request = StartSessionRequest {
            start,
            expected_terminal_profile: Some(expected_profile),
        };
        let request = self.preparation_request(session_id, "start", &request)?;
        let receipt = self
            .request_mutation_with_outcome::<Body>(request, epoch)
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    fn preparation_request(
        &self,
        session_id: &str,
        route: &str,
        body: &impl serde::Serialize,
    ) -> Result<reqwest::RequestBuilder, DaemonClientError> {
        let url = format!(
            "{}/{}/{}",
            self.sessions_url,
            transport::path_segment(session_id)?,
            route,
        );
        Ok(self
            .http
            .post(url)
            .json(body)
            .timeout(SANDBOX_PREPARATION_WINDOW))
    }

    pub async fn move_session_group(
        &self,
        session_id: &str,
        destination: GroupLocation,
        identifier: String,
        epoch: &str,
    ) -> Result<MutationReceipt<MoveSessionGroupOutcome>, DaemonClientError> {
        let mutation = SessionMutation::Group(UpdateGroupBody::Move {
            destination,
            identifier,
        });
        self.request_mutation_with_outcome(
            self.session_mutation_request(session_id, &mutation)?,
            epoch,
        )
        .await
    }

    fn session_mutation_request(
        &self,
        session_id: &str,
        mutation: &SessionMutation,
    ) -> Result<reqwest::RequestBuilder, DaemonClientError> {
        let route = mutation.route();
        match mutation {
            SessionMutation::Start(body) => {
                return self.preparation_request(session_id, route, body)
            }
            SessionMutation::Restart(body) => {
                return self.preparation_request(session_id, route, body)
            }
            _ => {}
        }
        let url = format!(
            "{}/{}/{}",
            self.sessions_url,
            transport::path_segment(session_id)?,
            route,
        );
        Ok(match mutation {
            SessionMutation::AbandonPurge(body) => self.http.post(url).json(body),
            SessionMutation::StopAuxiliary(target) => self.http.post(url).json(target),
            SessionMutation::Stop => self.http.post(url),
            SessionMutation::Access => self.http.patch(url),
            _ => self.http.patch(url).json(mutation),
        })
    }

    pub async fn stop_terminal_session(
        &self,
        session_id: &str,
        body: &StopTerminalBody,
        epoch: &str,
    ) -> Result<MutationReceipt<StopTerminalOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}/stop-terminal",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: StopTerminalOutcome,
        }
        let receipt: MutationReceipt<Body> = self
            .request_mutation_with_outcome(self.http.post(url).json(body), epoch)
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    pub async fn restore_session(
        &self,
        session_id: &str,
        epoch: &str,
    ) -> Result<MutationReceipt<RestoreOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}/restore",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: RestoreOutcome,
        }
        let receipt: MutationReceipt<Body> = self
            .request_mutation_with_outcome(self.http.post(url), epoch)
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    pub async fn rename_session(
        &self,
        session_id: &str,
        body: &RenameSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<RenameOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: RenameOutcome,
        }
        let receipt: MutationReceipt<Body> = self
            .request_mutation_with_outcome_details(
                self.http
                    .patch(url)
                    .json(body)
                    .timeout(WORKTREE_EDIT_TIMEOUT),
                epoch,
                ErrorDetails::WorktreeEdit,
            )
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    pub async fn set_worktree_name(
        &self,
        session_id: &str,
        body: &SetWorktreeNameBody,
        epoch: &str,
    ) -> Result<MutationReceipt<WorktreeEditOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}/worktree-name",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: WorktreeEditOutcome,
        }
        let receipt: MutationReceipt<Body> = self
            .request_mutation_with_outcome_details(
                self.http
                    .patch(url)
                    .json(body)
                    .timeout(WORKTREE_EDIT_TIMEOUT),
                epoch,
                ErrorDetails::WorktreeEdit,
            )
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    pub async fn attach_session_project(
        &self,
        session_id: &str,
        body: &AttachProjectBody,
        epoch: &str,
    ) -> Result<MutationReceipt<AttachProjectOutcome>, DaemonClientError> {
        let request = self.preparation_request(session_id, "projects", body)?;
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: AttachProjectOutcome,
        }
        let receipt: MutationReceipt<Body> =
            self.request_mutation_with_outcome(request, epoch).await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    pub async fn trash_session(
        &self,
        session_id: &str,
        body: &TrashSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<TrashOutcome>, DaemonClientError> {
        let url = format!(
            "{}/{}/trash",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        #[derive(serde::Deserialize)]
        struct Body {
            outcome: TrashOutcome,
        }
        let receipt: MutationReceipt<Body> = self
            .request_mutation_with_outcome(self.http.post(url).json(body), epoch)
            .await?;
        Ok(MutationReceipt {
            cursor: receipt.cursor,
            outcome: receipt.outcome.outcome,
        })
    }

    /// Request daemon-owned naming; apply the receipt snapshot before using changed titles.
    pub async fn smart_rename_session(
        &self,
        session_id: &str,
        epoch: &str,
    ) -> Result<MutationReceipt<SessionResponse>, DaemonClientError> {
        let url = format!(
            "{}/{}/smart-rename",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        self.request_mutation_with_outcome(
            self.http
                .post(url)
                .timeout(RENAME_DEADLINE + DEFAULT_TIMEOUT),
            epoch,
        )
        .await
    }

    pub async fn purge_session(
        &self,
        session_id: &str,
        body: &DeleteSessionBody,
        epoch: &str,
    ) -> Result<MutationReceipt<PurgeOutcome>, DaemonClientError> {
        self.request_mutation_with_outcome(self.purge_request(session_id, body)?, epoch)
            .await
    }

    /// Purge runs user hooks, so it outlives the default RPC deadline.
    fn purge_request(
        &self,
        session_id: &str,
        body: &DeleteSessionBody,
    ) -> Result<reqwest::RequestBuilder, DaemonClientError> {
        let url = format!(
            "{}/{}",
            self.sessions_url,
            transport::path_segment(session_id)?
        );
        Ok(self
            .http
            .delete(url)
            .json(body)
            .timeout(PURGE_DEADLINE + DEFAULT_TIMEOUT))
    }

    pub async fn mutate_project(
        &self,
        mutation: &ProjectMutation,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let request = match mutation {
            ProjectMutation::Create(body) => self
                .http
                .post(
                    self.sessions_url
                        .join("projects")
                        .map_err(|_| DaemonClientError::Transport)?,
                )
                .json(body),
            ProjectMutation::Update {
                target,
                name_or_path,
                patch,
            } => {
                let url = self
                    .sessions_url
                    .join(&format!(
                        "projects/{}",
                        transport::path_segment(name_or_path)?
                    ))
                    .map_err(|_| DaemonClientError::Transport)?;
                self.http.patch(url).query(target).json(patch)
            }
            ProjectMutation::Remove {
                target,
                name_or_path,
                anchored_path,
            } => {
                let url = self
                    .sessions_url
                    .join(&format!(
                        "projects/{}",
                        transport::path_segment(name_or_path)?
                    ))
                    .map_err(|_| DaemonClientError::Transport)?;
                let request = self.http.delete(url).query(target);
                match anchored_path {
                    Some(path) => request.query(&[("path", path)]),
                    None => request,
                }
            }
        };
        self.request_mutation(request, epoch).await
    }

    /// Create an explicit group, rejecting an existing path rather than merging it, and
    /// move any `sessions` into it in the same commit.
    pub async fn create_group(
        &self,
        group: &CreateGroupBody,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("groups")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.post(url).json(group), epoch)
            .await
    }

    /// Set the persisted collapsed state; repeating a value does not toggle it.
    pub async fn collapse_group(
        &self,
        body: &CollapseGroupBody,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("groups/collapse")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.patch(url).json(body), epoch)
            .await
    }

    /// Hide or unhide a group and every session under it; repeating a value changes nothing.
    pub async fn hide_group(
        &self,
        body: &HideGroupBody,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("groups/hide")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.patch(url).json(body), epoch)
            .await
    }

    /// Rename or move an entire group subtree, including empty groups.
    /// The returned cursor reflects the committed profiles in the runtime snapshot.
    pub async fn move_group(
        &self,
        body: &MoveGroupBody,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("groups")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.patch(url).json(body), epoch)
            .await
    }

    /// Change the shared sidebar grouping or sort.
    pub async fn set_sidebar_view(
        &self,
        body: &SidebarViewPatch,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("sidebar-view")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.patch(url).json(body), epoch)
            .await
    }

    /// Replace the shared Custom order of rows, of Repository headers, or both.
    pub async fn set_workspace_ordering(
        &self,
        body: &WorkspaceOrderingPatch,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = self
            .sessions_url
            .join("workspace-ordering")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation(self.http.put(url).json(body), epoch)
            .await
    }

    pub async fn reorder(
        &self,
        body: &ReorderBody,
        epoch: &str,
    ) -> Result<MutationReceipt<ReorderOutcome>, DaemonClientError> {
        let url = self
            .sessions_url
            .join("reorder")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation_with_outcome(self.http.post(url).json(body), epoch)
            .await
    }

    pub async fn delete_group(
        &self,
        body: &DeleteGroupBody,
        epoch: &str,
    ) -> Result<MutationReceipt<DeleteGroupOutcome>, DaemonClientError> {
        let url = self
            .sessions_url
            .join("groups")
            .map_err(|_| DaemonClientError::Transport)?;
        self.request_mutation_with_outcome(self.http.delete(url).json(body), epoch)
            .await
    }

    pub async fn set_session_id(
        &self,
        id: &str,
        body: &SetSessionIdBody,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let url = format!(
            "{}/{}/resume-target",
            self.sessions_url,
            transport::path_segment(id)?
        );
        self.request_mutation(self.http.patch(url).json(body), epoch)
            .await
    }

    pub async fn plan_session_import(
        &self,
        body: &SessionImportPlanBody,
        epoch: &str,
    ) -> Result<MutationReceipt<SessionImportPlan>, DaemonClientError> {
        let url = format!("{}/import/plan", self.sessions_url);
        self.request_maintenance_preview(self.http.post(url).json(body), epoch)
            .await
    }

    pub async fn apply_session_import(
        &self,
        body: &ApplyMaintenancePlanBody,
        epoch: &str,
    ) -> Result<SessionImportOutcome, DaemonClientError> {
        let url = format!("{}/import/apply", self.sessions_url);
        let request = self.http.post(url).json(body).timeout(EMPTY_TRASH_TIMEOUT);
        self.request_committed_outcome(request, epoch).await
    }

    pub async fn launch_session_import(
        &self,
        body: &ImportLaunchSelection,
        epoch: &str,
    ) -> Result<MutationReceipt<ImportedSessionLaunch>, DaemonClientError> {
        let url = format!("{}/import/launch", self.sessions_url);
        let request = self.http.post(url).json(body).timeout(EMPTY_TRASH_TIMEOUT);
        self.request_mutation_with_outcome(request, epoch).await
    }

    pub async fn plan_worktree_cleanup(
        &self,
        body: &WorktreeCleanupPlanBody,
        epoch: &str,
    ) -> Result<MutationReceipt<WorktreeCleanupPlan>, DaemonClientError> {
        let url = format!("{}/worktree-cleanup/plan", self.sessions_url);
        self.request_maintenance_preview(self.http.post(url).json(body), epoch)
            .await
    }

    pub async fn apply_worktree_cleanup(
        &self,
        body: &ApplyMaintenancePlanBody,
        epoch: &str,
    ) -> Result<WorktreeCleanupOutcome, DaemonClientError> {
        let url = format!("{}/worktree-cleanup/apply", self.sessions_url);
        let request = self.http.post(url).json(body).timeout(EMPTY_TRASH_TIMEOUT);
        self.request_committed_outcome(request, epoch).await
    }

    pub async fn plan_orphan_sessions(
        &self,
        body: &OrphanSessionPlanBody,
        epoch: &str,
    ) -> Result<MutationReceipt<OrphanSessionPlan>, DaemonClientError> {
        let url = format!("{}/orphan-cleanup/plan", self.sessions_url);
        self.request_maintenance_preview(self.http.post(url).json(body), epoch)
            .await
    }

    pub async fn apply_orphan_session_plan(
        &self,
        body: &OrphanSessionApplyBody,
        epoch: &str,
    ) -> Result<MutationReceipt<OrphanSessionOutcome>, DaemonClientError> {
        let url = format!("{}/orphan-cleanup/apply", self.sessions_url);
        self.request_mutation_with_outcome(self.http.post(url).json(body), epoch)
            .await
    }

    pub async fn empty_trash(
        &self,
        body: &EmptyTrashBody,
        epoch: &str,
    ) -> Result<MutationReceipt<EmptyTrashOutcome>, DaemonClientError> {
        self.empty_trash_within(body, epoch, EMPTY_TRASH_TIMEOUT)
            .await
    }

    async fn empty_trash_within(
        &self,
        body: &EmptyTrashBody,
        epoch: &str,
        timeout: Duration,
    ) -> Result<MutationReceipt<EmptyTrashOutcome>, DaemonClientError> {
        let url = format!("{}/empty-trash", self.sessions_url);
        self.request_mutation_with_outcome(self.http.post(url).json(body).timeout(timeout), epoch)
            .await
    }

    pub async fn archive_unused(
        &self,
        body: &ArchiveUnusedBody,
        epoch: &str,
    ) -> Result<MutationReceipt<ArchiveUnusedOutcome>, DaemonClientError> {
        let url = format!("{}/archive-unused", self.sessions_url);
        let request = self.http.post(url).json(body).timeout(PURGE_DEADLINE);
        self.request_mutation_with_outcome(request, epoch).await
    }

    pub async fn mutate_profile(
        &self,
        mutation: &ProfileMutation,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let request = match mutation {
            ProfileMutation::Create(body) => self
                .http
                .post(
                    self.sessions_url
                        .join("profiles")
                        .map_err(|_| DaemonClientError::Transport)?,
                )
                .json(body),
            ProfileMutation::Rename { name, body } => {
                let url = self
                    .sessions_url
                    .join(&format!(
                        "profiles/{}/rename",
                        transport::path_segment(name)?
                    ))
                    .map_err(|_| DaemonClientError::Transport)?;
                self.http.patch(url).json(body)
            }
            ProfileMutation::Delete { name, query } => {
                let url = self
                    .sessions_url
                    .join(&format!("profiles/{}", transport::path_segment(name)?))
                    .map_err(|_| DaemonClientError::Transport)?;
                self.http.delete(url).query(query)
            }
            ProfileMutation::SetDefault(body) => self
                .http
                .patch(
                    self.sessions_url
                        .join("default-profile")
                        .map_err(|_| DaemonClientError::Transport)?,
                )
                .json(body),
        };
        self.request_mutation(request, epoch).await
    }

    async fn request_mutation(
        &self,
        request: reqwest::RequestBuilder,
        epoch: &str,
    ) -> Result<RuntimeCursor, DaemonClientError> {
        let mut response = self
            .request_response(request.header(RUNTIME_EPOCH_HEADER, epoch))
            .await?;
        let cursor = mutation_cursor(response.headers(), epoch)?;
        discard_bounded_body(&mut response).await?;
        Ok(cursor)
    }

    async fn request_maintenance_preview<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        epoch: &str,
    ) -> Result<MutationReceipt<T>, DaemonClientError> {
        self.request_mutation_with_outcome(request.timeout(MAINTENANCE_PREVIEW_TIMEOUT), epoch)
            .await
    }

    async fn request_committed_outcome<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        epoch: &str,
    ) -> Result<T, DaemonClientError> {
        let response = self
            .request_response(request.header(RUNTIME_EPOCH_HEADER, epoch))
            .await?;
        validate_receipt_epoch(response.headers(), epoch)?;
        decode_json(response).await
    }

    async fn request_mutation_with_outcome<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        epoch: &str,
    ) -> Result<MutationReceipt<T>, DaemonClientError> {
        self.request_mutation_with_outcome_details(request, epoch, ErrorDetails::Default)
            .await
    }

    async fn request_mutation_with_outcome_details<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        epoch: &str,
        details: ErrorDetails,
    ) -> Result<MutationReceipt<T>, DaemonClientError> {
        let response = self
            .request_response_with_peer(request.header(RUNTIME_EPOCH_HEADER, epoch), None, details)
            .await?;
        let cursor = mutation_cursor(response.headers(), epoch)?;
        let outcome = decode_json(response).await?;
        Ok(MutationReceipt { cursor, outcome })
    }

    fn should_read_error_body(&self, code: Option<ApiErrorCode>) -> bool {
        if matches!(
            code,
            Some(
                ApiErrorCode::AttachProjectRefused
                    | ApiErrorCode::AttachBranchExists
                    | ApiErrorCode::OutcomeUnconfirmed
            )
        ) {
            return self.is_unix() && !self.authenticated();
        }
        !self.authenticated()
            && (!self.is_unix()
                || matches!(
                    code,
                    Some(
                        ApiErrorCode::CreateHookFailed
                            | ApiErrorCode::StartFailed
                            | ApiErrorCode::SandboxLoginRequired
                            | ApiErrorCode::SandboxLoginUnsupported
                            | ApiErrorCode::BeforeStartHookFailed
                            | ApiErrorCode::WorktreeRestoreFailed
                            | ApiErrorCode::AgentExtensionRefused
                            | ApiErrorCode::PluginTerminalFailed
                            | ApiErrorCode::ContainerRemovalRequired
                            | ApiErrorCode::ContainerLeaveRequired
                            | ApiErrorCode::SandboxUnreachable
                            | ApiErrorCode::ResumeTargetRefused
                            | ApiErrorCode::ImportRefused
                            | ApiErrorCode::StaleTarget
                            | ApiErrorCode::MaintenanceUnavailable
                    )
                ))
    }

    async fn request_response(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, DaemonClientError> {
        self.request_response_with_peer(request, None, ErrorDetails::Default)
            .await
    }

    async fn request_response_with_peer(
        &self,
        mut request: reqwest::RequestBuilder,
        expected_peer: Option<u32>,
        details: ErrorDetails,
    ) -> Result<reqwest::Response, DaemonClientError> {
        for (name, value) in &self.credentials {
            request = request.header(name.clone(), value.clone());
        }
        let mut request = request.build().map_err(|_| DaemonClientError::Transport)?;
        let creating =
            request.method() == reqwest::Method::POST && request.url() == &self.sessions_url;
        if request.timeout().is_none() {
            *request.timeout_mut() = Some(DEFAULT_TIMEOUT);
        }
        let expected_epoch = {
            let mut values = request.headers().get_all(RUNTIME_EPOCH_HEADER).iter();
            let value = values.next();
            if values.next().is_none() {
                value.cloned()
            } else {
                None
            }
        };
        let response = self.execute(request, expected_peer).await?;
        self.check_response(response, creating, expected_epoch.as_ref(), details)
            .await
    }

    async fn check_response(
        &self,
        mut response: reqwest::Response,
        creating: bool,
        expected_epoch: Option<&HeaderValue>,
        details: ErrorDetails,
    ) -> Result<reqwest::Response, DaemonClientError> {
        let status = response.status();
        if !status.is_success() {
            let code = ApiErrorCode::from_headers(status, response.headers(), false);
            if details == ErrorDetails::WorktreeEdit {
                let (body, truncated) = self.worktree_edit_error_body(&mut response, code).await;
                return Err(DaemonClientError::Status {
                    status,
                    code,
                    body,
                    truncated,
                });
            }
            if details == ErrorDetails::TerminalAttach {
                let (body, truncated) = if self.is_unix()
                    && !self.authenticated()
                    && matches!(
                        code,
                        Some(
                            ApiErrorCode::SessionNotRunning
                                | ApiErrorCode::SurfaceUnavailable
                                | ApiErrorCode::LaunchIndeterminate
                        )
                    ) {
                    self.read_error_body(&mut response).await?
                } else {
                    (String::new(), false)
                };
                return Err(DaemonClientError::Status {
                    status,
                    code,
                    body,
                    truncated,
                });
            }
            if matches!(
                code,
                Some(
                    ApiErrorCode::StartFailed
                        | ApiErrorCode::SandboxMigrationDeferred
                        | ApiErrorCode::SandboxMigrationFailed
                        | ApiErrorCode::ResumeFailed
                        | ApiErrorCode::LaunchIndeterminate
                        | ApiErrorCode::ManagedResumeRefused(_)
                        | ApiErrorCode::PurgeFailed
                )
            ) {
                if let Some(epoch) = expected_epoch.and_then(|value| value.to_str().ok()) {
                    if code == Some(ApiErrorCode::PurgeFailed)
                        || code.is_some_and(|code| code.sandbox_migration_message().is_some())
                        || response.headers().contains_key(RUNTIME_EPOCH_HEADER)
                        || response.headers().contains_key(RUNTIME_REVISION_HEADER)
                    {
                        let cursor = mutation_cursor(response.headers(), epoch)?;
                        let code = code.unwrap();
                        let message = if code == ApiErrorCode::ResumeFailed
                            && details == ErrorDetails::GuardedTerminalRestart
                        {
                            #[derive(serde::Deserialize)]
                            struct Refusal {
                                resume_session_id: String,
                            }
                            decode_json_bounded::<Refusal>(response, MAX_ERROR_BODY_BYTES)
                                .await
                                .ok()
                                .map(|body| body.resume_session_id)
                                .filter(|id| {
                                    !id.is_empty()
                                        && !id.starts_with('-')
                                        && id.len() <= 256
                                        && id.bytes().all(|b| {
                                            b.is_ascii_alphanumeric() || b"-_.".contains(&b)
                                        })
                                })
                                .map(|id| {
                                    format!(
                                        "Resume failed for sid {id}; preserved for explicit retry"
                                    )
                                })
                        } else if code == ApiErrorCode::StartFailed
                            && self.is_unix()
                            && self.should_read_error_body(Some(code))
                        {
                            self.read_error_body(&mut response)
                                .await
                                .ok()
                                .and_then(|(body, _)| rejection_message(&body))
                        } else {
                            None
                        };
                        return Err(DaemonClientError::Committed {
                            cursor,
                            code,
                            message,
                        });
                    }
                } else if code == Some(ApiErrorCode::PurgeFailed)
                    || code.is_some_and(|code| code.sandbox_migration_message().is_some())
                {
                    return Err(DaemonClientError::InvalidMutationReceipt);
                }
            }
            // Finite rejections and 401 never retain a response body.
            if matches!(
                code,
                Some(
                    ApiErrorCode::LifecycleLocked
                        | ApiErrorCode::TrashIncomplete
                        | ApiErrorCode::LifecycleSuperseded
                        | ApiErrorCode::ManagedResumeRefused(_)
                        | ApiErrorCode::LaunchIndeterminate
                        | ApiErrorCode::SandboxMigrationDeferred
                        | ApiErrorCode::SandboxMigrationFailed
                )
            ) || status == StatusCode::UNAUTHORIZED
            {
                return Err(DaemonClientError::Status {
                    status,
                    code,
                    body: String::new(),
                    truncated: false,
                });
            }
            if creating
                && !(self.is_unix()
                    && code == Some(ApiErrorCode::CreateHookFailed)
                    && self.should_read_error_body(code))
            {
                let (body, truncated) = self.read_error_body(&mut response).await?;
                let body = public_creation_failure(&body, self.is_unix() && !self.authenticated());
                return Err(DaemonClientError::Status {
                    status,
                    code,
                    body,
                    truncated,
                });
            }
            if code == Some(ApiErrorCode::PinSelectionRefused) {
                let body = decode_json_bounded(response, MAX_ERROR_BODY_BYTES).await?;
                return Err(DaemonClientError::PinSelection(body));
            }
            if details == ErrorDetails::SetBase
                && code == Some(ApiErrorCode::SetBaseSelectionRefused)
            {
                let body = decode_json_bounded(response, MAX_ERROR_BODY_BYTES).await?;
                return Err(DaemonClientError::SetBaseSelectionRefused(body));
            }
            if details == ErrorDetails::SetBase
                && matches!(
                    code,
                    Some(ApiErrorCode::SetBaseRepoRefused | ApiErrorCode::DiffBaseSuperseded)
                )
            {
                let refusal: SetBaseRefusal =
                    decode_json_bounded(response, MAX_ERROR_BODY_BYTES).await?;
                if Some(refusal.code()) != code {
                    return Err(DaemonClientError::AuthenticatedDecode);
                }
                return Err(DaemonClientError::SetBaseRefused(refusal));
            }
            if !self.should_read_error_body(code) {
                return Err(DaemonClientError::Status {
                    status,
                    code,
                    body: String::new(),
                    truncated: false,
                });
            }
            let (body, truncated) = self.read_error_body(&mut response).await?;
            return Err(DaemonClientError::Status {
                status,
                code,
                body,
                truncated,
            });
        }
        Ok(response)
    }

    async fn execute(
        &self,
        request: reqwest::Request,
        expected_pid: Option<u32>,
    ) -> Result<reqwest::Response, DaemonClientError> {
        #[cfg(unix)]
        if let Some(unix) = &self.unix {
            return unix.execute(request, expected_pid).await;
        }
        if expected_pid.is_some() {
            return Err(DaemonClientError::PeerIdentity);
        }
        transport::execute(&self.http, request).await
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, DaemonClientError> {
        self.request_json_with_peer(request, None).await
    }

    async fn request_json_with_peer<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        expected_peer: Option<u32>,
    ) -> Result<T, DaemonClientError> {
        let mut response = self
            .request_response_with_peer(request, expected_peer, ErrorDetails::Default)
            .await?;
        let body = read_bounded_body(&mut response, MAX_SUCCESS_BODY_BYTES).await?;
        serde_json::from_slice(&body).map_err(|error| {
            if self.authenticated() || self.is_unix() {
                DaemonClientError::AuthenticatedDecode
            } else {
                DaemonClientError::Decode(error)
            }
        })
    }

    async fn worktree_edit_error_body(
        &self,
        response: &mut reqwest::Response,
        code: Option<ApiErrorCode>,
    ) -> (String, bool) {
        use ApiErrorCode::*;

        let eligible = match code {
            Some(code) => matches!(
                code,
                ContainerRemovalRequired
                    | ContainerLeaveRequired
                    | SandboxUnreachable
                    | SessionRunning
                    | DuplicateSession
                    | WorktreeTied
                    | WorktreeEditConflict
                    | WorktreeNotManaged
                    | WorktreeNameUnchanged
                    | RenameBranchExists
                    | RenameBranchShared
                    | RenameBranchInvalid
                    | RenameBranchProtected
                    | RenameBranchNotManaged
                    | RenameBranchNotTied
                    | OutcomeUnconfirmed
            ),
            None => {
                !response.headers().contains_key(ERROR_CODE_HEADER)
                    && matches!(
                        response.status(),
                        StatusCode::BAD_REQUEST
                            | StatusCode::CONFLICT
                            | StatusCode::INTERNAL_SERVER_ERROR
                            | StatusCode::SERVICE_UNAVAILABLE
                    )
            }
        };
        if !eligible {
            return (String::new(), false);
        }

        let Ok(bytes) = read_bounded_body(response, MAX_ERROR_BODY_BYTES).await else {
            return (String::new(), true);
        };
        let Ok(body) = String::from_utf8(bytes) else {
            return (String::new(), false);
        };
        let Some(message) = rejection_message(&body) else {
            return (String::new(), false);
        };
        // Never keep the prefix: earlier Daemons can include paths or endpoints there.
        for notice in [SANDBOX_REMOVED_NOTICE, RECORDED_ASIDE_REMOVED_NOTICE] {
            if message.ends_with(notice) {
                return (notice.into(), false);
            }
        }
        if self.is_unix()
            && !self.authenticated()
            && matches!(
                code,
                Some(ContainerRemovalRequired | ContainerLeaveRequired | SandboxUnreachable)
            )
        {
            return (body, false);
        }
        (String::new(), false)
    }

    async fn read_error_body(
        &self,
        response: &mut reqwest::Response,
    ) -> Result<(String, bool), DaemonClientError> {
        tokio::time::timeout_at(transport::response_deadline(response), async {
            let mut bytes = Vec::with_capacity(MAX_ERROR_BODY_BYTES);
            let mut truncated = false;
            while let Some(chunk) = response.chunk().await.map_err(transport::request_error)? {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len());
                if chunk.len() > remaining {
                    bytes.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }

            let mut body = String::from_utf8_lossy(&bytes).into_owned();
            if body.len() > MAX_ERROR_BODY_BYTES {
                truncate_utf8(&mut body, MAX_ERROR_BODY_BYTES);
                truncated = true;
            }
            Ok((body, truncated))
        })
        .await
        .map_err(|_| DaemonClientError::Timeout)?
    }
}

fn validate_receipt_epoch(
    headers: &reqwest::header::HeaderMap,
    expected_epoch: &str,
) -> Result<(), DaemonClientError> {
    error::single_header(headers, RUNTIME_EPOCH_HEADER)
        .filter(|value| !expected_epoch.is_empty() && value.as_bytes() == expected_epoch.as_bytes())
        .map(|_| ())
        .ok_or(DaemonClientError::InvalidMutationReceipt)
}

fn mutation_cursor(
    headers: &reqwest::header::HeaderMap,
    expected_epoch: &str,
) -> Result<RuntimeCursor, DaemonClientError> {
    validate_receipt_epoch(headers, expected_epoch)?;
    let revision = error::single_header(headers, RUNTIME_REVISION_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|revision| *revision > 0)
        .ok_or(DaemonClientError::InvalidMutationReceipt)?;
    Ok(RuntimeCursor {
        epoch: expected_epoch.into(),
        revision,
    })
}

async fn discard_bounded_body(response: &mut reqwest::Response) -> Result<(), DaemonClientError> {
    tokio::time::timeout_at(transport::response_deadline(response), async {
        let limit = MAX_SUCCESS_BODY_BYTES;
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(DaemonClientError::ResponseTooLarge { limit });
        }
        let mut remaining = limit;
        while let Some(chunk) = response.chunk().await.map_err(transport::request_error)? {
            remaining = remaining
                .checked_sub(chunk.len())
                .ok_or(DaemonClientError::ResponseTooLarge { limit })?;
        }
        Ok(())
    })
    .await
    .map_err(|_| DaemonClientError::Timeout)?
}

pub async fn decode_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, DaemonClientError> {
    decode_json_bounded(response, MAX_SUCCESS_BODY_BYTES).await
}

/// Decode JSON with a byte limit, capped at the largest representable byte buffer.
pub async fn decode_json_bounded<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<T, DaemonClientError> {
    let body = read_bounded_body(&mut response, limit).await?;
    serde_json::from_slice(&body).map_err(|error| {
        tracing::debug!(target: "daemon.client", %error, "daemon response decode failed");
        DaemonClientError::AuthenticatedDecode
    })
}

pub async fn decode_text(mut response: reqwest::Response) -> Result<String, DaemonClientError> {
    let body = read_bounded_body(&mut response, MAX_SUCCESS_BODY_BYTES).await?;
    String::from_utf8(body).map_err(|error| {
        tracing::debug!(target: "daemon.client", %error, "daemon response decode failed");
        DaemonClientError::AuthenticatedDecode
    })
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, DaemonClientError> {
    let limit = limit.min(isize::MAX as usize);
    let deadline = transport::response_deadline(response);
    tokio::time::timeout_at(deadline, async {
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(DaemonClientError::ResponseTooLarge { limit });
        }
        let capacity = response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or_default()
            .min(limit);
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| DaemonClientError::ResponseTooLarge { limit })?;
        while let Some(chunk) = response.chunk().await.map_err(transport::request_error)? {
            if chunk.len() > limit.saturating_sub(bytes.len()) {
                return Err(DaemonClientError::ResponseTooLarge { limit });
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| {
        tracing::debug!(
            target: "daemon.client",
            ?deadline,
            "daemon response body deadline passed"
        );
        DaemonClientError::Timeout
    })?
}

pub fn native_http_client(
    url: &Url,
    authenticated: bool,
) -> Result<reqwest::Client, DaemonClientError> {
    native_http_client_builder(url, authenticated)?
        .build()
        .map_err(|_| DaemonClientError::ClientBuild)
}

pub fn native_http_client_builder(
    url: &Url,
    authenticated: bool,
) -> Result<reqwest::ClientBuilder, DaemonClientError> {
    if authenticated && url.scheme() == "http" && !is_loopback_url(url) {
        return Err(DaemonClientError::InsecureCredentialTransport);
    }
    let mut builder = reqwest::Client::builder()
        .timeout(DEFAULT_TIMEOUT)
        .user_agent(concat!("aoe-daemon-client/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    if is_loopback_url(url) {
        builder = builder.no_proxy();
        if url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
        {
            builder = builder.resolve_to_addrs(
                "localhost",
                &[
                    std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                    std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
                ],
            );
        }
    }
    Ok(builder)
}

pub fn is_loopback_url(url: &Url) -> bool {
    url.host_str().is_some_and(is_loopback_host)
}

/// The host half of [`is_loopback_url`], for the callers that have read a host
/// rather than a URL. A name equal to `localhost` whatever its case, or a
/// loopback address.
pub fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || is_loopback_address(host)
}

/// The address half, for the callers that need to know whether the peer is the
/// machine they are on rather than whether it is named something friendly. A
/// name is not an answer here, because nothing in this predicate resolves one,
/// so a name the caller cannot check is not a loopback peer: only an address
/// that parses as a loopback `IpAddr`, so the whole of `127.0.0.0/8` and `::1`
/// and nothing else. A bracketed IPv6 authority keeps its brackets in a URL, so
/// they come off before the address is read.
pub fn is_loopback_address(host: &str) -> bool {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub fn native_url(base_url: &str) -> Result<Url, DaemonClientError> {
    let base = Url::parse(base_url).map_err(|_| DaemonClientError::InvalidBaseUrl {
        reason: "could not parse URL",
    })?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(DaemonClientError::InvalidBaseUrl {
            reason: "scheme must be http or https",
        });
    }
    if base.host().is_none() {
        return Err(DaemonClientError::InvalidBaseUrl {
            reason: "URL must include a host",
        });
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(DaemonClientError::InvalidBaseUrl {
            reason: "URL must not include credentials",
        });
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(DaemonClientError::InvalidBaseUrl {
            reason: "URL must not include a query or fragment",
        });
    }
    Ok(base)
}

pub fn sessions_url(base_url: &str) -> Result<Url, DaemonClientError> {
    let mut base = native_url(base_url)?;
    if !base.path().ends_with('/') {
        base.path_segments_mut()
            .map_err(|_| DaemonClientError::InvalidBaseUrl {
                reason: "URL cannot be used as a base",
            })?
            .push("");
    }
    base.join("api/sessions")
        .map_err(|_| DaemonClientError::InvalidBaseUrl {
            reason: "could not join sessions endpoint",
        })
}

pub fn authorization_header(
    bearer_token: Option<&str>,
) -> Result<Option<HeaderValue>, DaemonClientError> {
    let Some(token) = bearer_token else {
        return Ok(None);
    };
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(DaemonClientError::InvalidBearerToken);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| DaemonClientError::InvalidBearerToken)?;
    value.set_sensitive(true);
    Ok(Some(value))
}

fn sensitive_header(value: &str) -> Result<HeaderValue, DaemonClientError> {
    let mut value =
        HeaderValue::from_str(value).map_err(|_| DaemonClientError::InvalidSessionCredential)?;
    value.set_sensitive(true);
    Ok(value)
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    let mut boundary = max_bytes.min(value.len());
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
}

#[derive(serde::Deserialize)]
struct ProfileRow {
    name: String,
    is_default: bool,
}

fn default_of(rows: Vec<ProfileRow>) -> Option<String> {
    rows.into_iter().find(|r| r.is_default).map(|r| r.name)
}

#[cfg(test)]
mod left_container_client_tests {
    use super::*;
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::{Request, Response};

    async fn endpoint(
        method: &'static str,
        path: &'static str,
        body: serde_json::Value,
        response: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                let body = body.clone();
                async move {
                    assert_eq!(request.method(), method);
                    assert_eq!(request.uri().to_string(), path);
                    let bytes = request.into_body().collect().await.unwrap().to_bytes();
                    if body.is_null() {
                        assert!(bytes.is_empty());
                    } else {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                            body
                        );
                    }
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from_static(
                        response.as_bytes(),
                    ))))
                }
            });
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await
                .unwrap();
        });
        (base, server)
    }

    #[tokio::test]
    async fn left_container_client_uses_surface_query_and_session_scoped_post_body() {
        use serde_json::json;
        for (surface, query) in [
            (LeftContainerSurface::Tui, "tui"),
            (LeftContainerSurface::Web, "web"),
        ] {
            let path = match surface {
                LeftContainerSurface::Tui => {
                    "/api/app-state/left-container-acknowledgements?surface=tui"
                }
                LeftContainerSurface::Web => {
                    "/api/app-state/left-container-acknowledgements?surface=web"
                }
            };
            let (base, server) =
                endpoint("GET", path, serde_json::Value::Null, r#"{"session one":3}"#).await;
            let read = DaemonClient::new(&base, None)
                .unwrap()
                .left_container_acknowledgements(surface)
                .await
                .unwrap();
            assert_eq!(read.get("session one"), Some(&3));
            server.await.unwrap();
            let (base, server) = endpoint(
                "POST",
                "/api/sessions/session%20one/left-container-acknowledgement",
                json!({"surface":query,"count":2}),
                r#"{"count":3}"#,
            )
            .await;
            let saved = DaemonClient::new(&base, None)
                .unwrap()
                .acknowledge_left_container("session one", surface, 2)
                .await
                .unwrap();
            assert_eq!(saved.count, 3);
            server.await.unwrap();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
#[path = "transport_tests.rs"]
mod transport_tests;
