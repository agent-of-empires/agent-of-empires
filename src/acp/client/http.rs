//! HTTP client for the structured view daemon.
//!
//! One `HttpClient` per `DaemonEndpoint`; methods map 1:1 to the
//! per-session structured view REST surface (`/api/sessions/{id}/acp/*`).
//! Auth: the endpoint's optional `token` is sent as
//! `Authorization: Bearer <token>` on every request, never as a
//! query string, so it doesn't leak via logs or `ps`.

use crate::daemon::transport::path_segment;
use reqwest::{header, StatusCode};
use thiserror::Error;

use super::passphrase_session::{
    self, may_retry_with_login, select_credential, Credential, PassphraseSessionCache,
};
use crate::acp::elicitations::ElicitationResolution;
use crate::acp::protocol::{
    ApprovalDecisionWire, FilesResponse, PromptRequest, ReplayResponse, ResolveApprovalRequest,
    StopAcpWorkerBody, StopAcpWorkerReceipt, SwitchAgentRequest, SwitchAgentResponse,
    SwitchProviderRequest, SwitchProviderResponse,
};
use crate::daemon::DaemonEndpoint;
use crate::plugin::ui_state::{TerminalPage, UiSnapshot};

/// The daemon revives, waits for readiness and delivers before it answers a terminal send.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// The plugins' answer waits for this one, so a slow tmux must not hold it up.
const HOME_TERMINAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// ACP restart waits for sandbox preparation, hooks and the adapter handshake.
const ACP_RESTART_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const PLUGIN_PREVIEW_TIMEOUT: std::time::Duration =
    crate::plugin::EXECUTION_BUDGET.saturating_add(std::time::Duration::from_secs(10 * 60));

/// One active plugin command as the daemon reports it (`GET
/// /api/plugins/commands`), the source of truth the structured view resolves
/// keybinds against: for a session on a remote daemon the plugin may not be
/// installed on the TUI's own machine, so its local registry cannot resolve or
/// execute it. Mirrors the server's `PluginCommandView`; only the execution
/// fields are kept.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct PluginCommandView {
    pub fqid: String,
    pub plugin_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub keybinds: Vec<String>,
    #[serde(default)]
    pub action: Option<aoe_plugin_api::ClientAction>,
}

#[derive(Clone, Copy)]
enum ReplayKind {
    Live,
    /// Retained pages pinned to one history identity; an append is a 409.
    Retained,
    /// Retained pages bounded by the first page's high-water mark; appends
    /// are tolerated and pruning shows up as a sequence gap.
    RetainedSnapshot,
}

#[derive(Debug)]
pub struct RetainedReplay {
    pub transcript: crate::acp::transcript::RetainedTranscript,
    /// The first page's cap, not a later page's maximum.
    pub highest_seq: u64,
    /// Inclusive ranges of successfully folded sequence numbers.
    pub coverage: Vec<(u64, u64)>,
    pub incomplete: bool,
    pub history_identity: String,
}
#[derive(serde::Deserialize)]
struct PluginCommandsEnvelope {
    commands: Vec<PluginCommandView>,
}

/// Wire mirror of the daemon's `/acp/prompt` disposition.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct PromptDispatchWire {
    pub disposition: PromptDispositionWire,
    /// The queue row's id, present only on `queued`.
    #[serde(default)]
    pub queued_id: Option<String>,
    pub outcome: Option<PromptReplayOutcome>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDispositionWire {
    #[default]
    Sent,
    Steered,
    Queued,
    Replayed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptReplayOutcome {
    Queued,
    Delivered,
    Cleared,
    DeliveryUnknown,
}

/// Page size requested by [`HttpClient::replay_paged`]. Stays at or
/// under the server's `MAX_REPLAY_PAGE` so it is never clamped down.
pub const REPLAY_PAGE_SIZE: u64 = 1000;

/// `GET` and `PATCH /api/log-level` answers; each leaves out the fields the other owns.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct LogFilterReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    pub current: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reloadable: Option<bool>,
    pub ephemeral: bool,
}

/// Acp daemon HTTP client. Cheap to clone; the underlying
/// `reqwest::Client` is reference-counted.
#[derive(Clone)]
pub struct HttpClient {
    http: reqwest::Client,
    sessions_url: std::sync::Arc<reqwest::Url>,
    endpoint: DaemonEndpoint,
    passphrase_session: PassphraseSessionCache,
    #[cfg(test)]
    headers_observed: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The cached routing URL follows the endpoint's credential-aware
        // redaction policy instead of exposing a second copy in Debug.
        f.debug_struct("HttpClient")
            .field("http", &self.http)
            .field("endpoint", &self.endpoint)
            .field("passphrase_session", &self.passphrase_session)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("daemon HTTP request or response failed")]
    Transport,
    #[error("plugin command not sent")]
    NotSent,
    #[error("structured view session {0} not found on the daemon")]
    SessionNotFound(String),
    #[error(
        "the selected Daemon does not support safe ACP restart; upgrade and restart it on its host"
    )]
    AcpRestartUnsupported,
    #[error(
        "the selected Daemon does not support stopping an exact ACP worker; upgrade and restart it on its host"
    )]
    AcpWorkerStopUnsupported,
    #[error(
        "the selected Daemon does not support Worker-only ACP kill; upgrade and restart it on its host"
    )]
    AcpWorkerKillUnsupported,
    #[error("ACP stop committed; Worker retirement is pending")]
    AcpWorkerRetirementPending,
    #[error("The current recovery no longer allows Retry; no input sent")]
    RecoveryRetryRefused,
    #[error("structured view session {0} not found on the daemon, or the daemon predates cancelling a named turn; check the id or restart it with `aoe serve --restart`")]
    NamedCancelNotFound(String),
    #[error("approval already resolved")]
    ApprovalGone,
    #[error("daemon is read-only (started with --read-only); request refused")]
    ReadOnly,
    #[error("local plugin directories and --dev require a verified local Daemon Unix socket peer; remote endpoints cannot read Client paths")]
    LocalPluginSourceRequired,
    #[error("plugin preview failed; check the source, manifest, host compatibility and GitHub access on the Daemon host{}", cause_suffix(.0))]
    PluginPreviewFailed(String),
    #[error("plugin changes are blocked on the Daemon host: aoe could not prove that a plugin command had finished. There, {steps}", steps = crate::plugin::install::RECOVERY_STEPS)]
    PluginRecoveryRequired,
    #[error("plugin id uses a reserved namespace (aoe.* / agent-of-empires.*) and is not featured-verified; only a featured-verified plugin may claim one")]
    PluginReservedNamespace,
    #[error("plugin release is not pinned in this build's featured index; upgrade aoe before installing it{}", cause_suffix(.0))]
    PluginVersionUnpinned(String),
    #[error("plugin source tree does not match its pinned featured release; the release may have been replaced")]
    PluginTreeHashMismatch,
    #[error("another plugin operation is running; wait for its outcome and inspect the plugin state before submitting again")]
    PluginJobActive,
    #[error("plugin is already installed; run `aoe plugin update <id>` or `aoe plugin uninstall <id>` on the same Daemon endpoint")]
    PluginAlreadyInstalled,
    #[error(
        "The command did not run: its plugin is not running. Open Manage plugins to check it."
    )]
    PluginWorkerNotRunning,
    #[error("The command did not run: its plugin no longer offers it.")]
    PluginCommandNotFound,
    #[error("The command did not run: the session no longer exists.")]
    PluginCommandSessionNotFound,
    #[error("The command did not run: plugins are not running on the daemon.")]
    PluginHostNotRunning,
    #[error("subagent cannot be cancelled")]
    SubagentNotCancellable,
    #[error("the daemon does not support clearing selected queued prompts; upgrade or restart it")]
    ScopedQueueClearUnsupported,
    #[error(
        "that turn is no longer running (current turn_seq: {}, highest_seq: {highest_seq}); nothing was changed",
        turn_seq.map_or_else(|| "none".to_string(), |s| s.to_string())
    )]
    StaleTarget {
        turn_seq: Option<u64>,
        highest_seq: u64,
    },
    #[error("reviving the session is required to accept this prompt; retry without --no-revive")]
    RevivalRequired,
    #[error("Auto-name skipped: the session changed or no title could be applied")]
    SmartRenameSkipped,
    #[error("The naming agent failed; check its availability and try again")]
    SmartRenameFailed,
    #[error("Auto-name timed out; other sessions may be naming. Try again shortly")]
    SmartRenameTimeout,
    // A 401 can mean token, passphrase or device authentication failed.
    #[error("daemon rejected the request (401); restart `aoe serve` or check `--auth` mode")]
    Unauthorized,
    #[error("daemon returned HTTP {status}: {body}")]
    Server { status: StatusCode, body: String },
    #[error(transparent)]
    Daemon(#[from] crate::daemon::DaemonClientError),
}

/// `GET /api/sandbox/image-status`, the fields a client reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SandboxImageStatus {
    pub image: String,
    #[serde(flatten)]
    pub state: SandboxImageAvailability,
    pub dismissed: bool,
    pub checks_enabled: bool,
    pub sandbox_in_use: bool,
    pub pull: crate::containers::image_pull::PullState,
    /// The running pull's id, which a cancel names; absent from a Daemon that has none.
    #[serde(default)]
    pub flight: Option<u64>,
    /// The id of the pull an outcome in `pull` is of; absent from a Daemon that has none.
    #[serde(default)]
    pub outcome_flight: Option<u64>,
    /// Why this Daemon won't pull; `pull_command` is then what to run instead.
    pub pull_blocked: Option<String>,
    pub pull_command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SandboxImageAvailability {
    Available {
        remote_digest: String,
    },
    Current,
    Unknown {
        reason: String,
    },
    CheckFailed {
        error: String,
    },
    /// A state a newer Daemon reports that this client doesn't know. Not `Unknown`, which is
    /// the Daemon's own "no answer from the check".
    #[serde(other)]
    Unrecognized,
}

/// What `image-pull` and `image-pull/cancel` answer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SandboxPullReply {
    pub pull: crate::containers::image_pull::PullState,
    /// The pull this request started or joined, or a cancel's pull while it still runs.
    #[serde(default)]
    pub flight: Option<u64>,
    /// A cancel's pull once it ended, as in [`SandboxImageStatus::outcome_flight`].
    #[serde(default)]
    pub outcome_flight: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum CodedError {
    #[error("daemon returned HTTP {status}")]
    Api {
        status: StatusCode,
        code: Option<crate::daemon::ApiErrorCode>,
        text: String,
    },
    #[error(transparent)]
    Http(#[from] HttpError),
}

impl CodedError {
    pub fn into_http(self) -> HttpError {
        match self {
            Self::Http(error) => error,
            Self::Api { status, code, text } => match classify_code(status, code, None, false) {
                HttpError::Server { status, body } => HttpError::Server {
                    status,
                    body: brief_body(status, body, &text),
                },
                other => other,
            },
        }
    }
}

impl From<reqwest::Error> for HttpError {
    fn from(_: reqwest::Error) -> Self {
        Self::Transport
    }
}

pub(super) fn api_join_prefix(base_url: &str) -> &str {
    base_url.strip_suffix('/').unwrap_or(base_url)
}

impl HttpClient {
    pub fn new(endpoint: DaemonEndpoint) -> Result<Self, HttpError> {
        let url = crate::daemon::sessions_url(&endpoint.base_url)?;
        let token = endpoint.bearer_token();
        crate::daemon::authorization_header(token)?;
        let http = crate::daemon::native_http_client(&url, token.is_some())?;
        Ok(Self {
            http,
            sessions_url: std::sync::Arc::new(url),
            endpoint,
            passphrase_session: PassphraseSessionCache::default(),
            #[cfg(test)]
            headers_observed: None,
        })
    }

    // Only direct URL joins remove the separator they supply themselves.
    // Delegated clients and authentication retain the configured endpoint.
    fn request_prefix(&self) -> &str {
        api_join_prefix(&self.endpoint.base_url)
    }

    /// `GET /api/sessions/{id}/acp/replay?since=N`. Unbounded fetch
    /// (no `limit`): the server still applies its default page bound, so
    /// this returns at most one page. Used by the status probe, which
    /// only reads the metadata (`highest_seq`/`lowest_seq`) and passes
    /// `since=u64::MAX` so no frames come back. History consumers should
    /// use [`replay_paged`](Self::replay_paged) instead.
    pub async fn replay(&self, session_id: &str, since: u64) -> Result<ReplayResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/replay?since={}",
            self.request_prefix(),
            path_segment(session_id)?,
            since
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        decode_replay(res).await
    }

    /// `GET /api/sessions/{id}/acp/replay?since=N&limit=L`. One page.
    pub async fn replay_page(
        &self,
        session_id: &str,
        since: u64,
        limit: u64,
    ) -> Result<ReplayResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/replay?since={}&limit={}&handoffs=1",
            self.request_prefix(),
            path_segment(session_id)?,
            since,
            limit
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        decode_replay(res).await
    }

    pub async fn replay_retained_page(
        &self,
        session_id: &str,
        since: u64,
        limit: u64,
        identity: Option<&str>,
    ) -> Result<ReplayResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/replay?since={since}&limit={limit}&view=retained&handoffs=1",
            self.request_prefix(),
            path_segment(session_id)?,
        );
        let mut request = self.http.get(&url);
        if let Some(identity) = identity {
            request = request.query(&[("history_identity", identity)]);
        }
        let res = check_status(self.execute(request).await?, session_id)?;
        decode_replay(res).await
    }

    /// Live replay stops for reset after loss; retained replay keeps reading.
    async fn replay_pages(
        &self,
        session_id: &str,
        since: u64,
        page_size: u64,
        kind: ReplayKind,
        mut consume: impl FnMut(ReplayResponse, u64),
    ) -> Result<(u64, Option<u64>, bool), HttpError> {
        let mut cursor = since;
        let mut target = None;
        let mut any_lost = false;
        let mut expected_identity: Option<String> = None;
        loop {
            let page = if matches!(kind, ReplayKind::RetainedSnapshot) {
                self.replay_retained_page(session_id, cursor, page_size, None)
                    .await?
            } else if matches!(kind, ReplayKind::Retained) {
                self.replay_retained_page(
                    session_id,
                    cursor,
                    page_size,
                    expected_identity.as_deref(),
                )
                .await?
            } else {
                self.replay_page(session_id, cursor, page_size).await?
            };
            if matches!(kind, ReplayKind::Retained | ReplayKind::RetainedSnapshot) {
                let identity = page
                    .history_identity
                    .as_deref()
                    .ok_or(HttpError::Transport)?;
                if matches!(kind, ReplayKind::Retained)
                    && expected_identity
                        .as_deref()
                        .is_some_and(|expected| expected != identity)
                {
                    return Err(HttpError::Server {
                        status: StatusCode::CONFLICT,
                        body: "retained history changed during read".into(),
                    });
                }
                if expected_identity.is_none() {
                    expected_identity = Some(identity.to_owned());
                }
            }
            let cap = *target.get_or_insert(page.highest_seq);
            let (highest_seq, lowest_seq, lost) = (page.highest_seq, page.lowest_seq, page.lost);
            any_lost |= lost;
            let (next_cursor, has_more) = (page.next_cursor, page.has_more);
            consume(page, cap);
            match next_cursor {
                Some(next)
                    if (!lost || !matches!(kind, ReplayKind::Live))
                        && has_more
                        && next > cursor
                        && next < cap =>
                {
                    cursor = next;
                }
                _ => return Ok((highest_seq, lowest_seq, any_lost)),
            }
        }
    }

    /// Accumulate raw frames inside the first page's snapshot window. Events
    /// appended later arrive over the live WS; a retention gap stops replay.
    pub async fn replay_paged(
        &self,
        session_id: &str,
        since: u64,
        page_size: u64,
    ) -> Result<ReplayResponse, HttpError> {
        let mut frames = Vec::new();
        let (highest_seq, lowest_seq, lost) = self
            .replay_pages(session_id, since, page_size, ReplayKind::Live, |page, _| {
                frames.extend(page.frames);
            })
            .await?;
        Ok(ReplayResponse {
            frames,
            lost,
            highest_seq,
            lowest_seq,
            next_cursor: None,
            has_more: false,
            rows: None,
            history_identity: None,
            recorded_at: Default::default(),
        })
    }

    /// One page of folded rows ending below seq `before` (`u64::MAX` for the
    /// newest). `next_cursor` is the `before` for the next older page.
    pub async fn replay_rows_before(
        &self,
        session_id: &str,
        before: u64,
        limit: u64,
    ) -> Result<ReplayResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/replay?before={}&limit={}&view=rows",
            self.request_prefix(),
            path_segment(session_id)?,
            before,
            limit
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        decode_replay(res).await
    }

    /// Fold retained raw events once, preserving reducer state across pages.
    pub async fn replay_retained_paged(
        &self,
        session_id: &str,
        page_size: u64,
    ) -> Result<RetainedReplay, HttpError> {
        self.fold_retained(session_id, 0, page_size, ReplayKind::Retained)
            .await
    }

    /// Snapshot of events after `since`, bounded by the first page's high-water
    /// mark. Unlike [`Self::replay_retained_paged`], live appends do not abort it.
    pub async fn replay_retained_snapshot_since(
        &self,
        session_id: &str,
        since: u64,
        page_size: u64,
    ) -> Result<RetainedReplay, HttpError> {
        self.fold_retained(session_id, since, page_size, ReplayKind::RetainedSnapshot)
            .await
    }

    async fn fold_retained(
        &self,
        session_id: &str,
        since: u64,
        page_size: u64,
        kind: ReplayKind,
    ) -> Result<RetainedReplay, HttpError> {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        let mut last_seen = since;
        let mut snapshot_highest = 0;
        let mut incomplete = false;
        let mut coverage: Vec<(u64, u64)> = Vec::new();
        let mut history_identity = None;
        let (_, _, reported_lost) = self
            .replay_pages(session_id, since, page_size, kind, |mut page, cap| {
                if history_identity.is_none() {
                    history_identity = page.history_identity.take();
                }
                snapshot_highest = cap;
                let recorded = std::mem::take(&mut page.recorded_at);
                for frame in page.frames {
                    if frame.seq <= last_seen || frame.seq > cap {
                        continue;
                    }
                    incomplete |= frame.seq != last_seen.saturating_add(1);
                    last_seen = frame.seq;
                    match coverage.last_mut() {
                        Some((_, end)) if end.checked_add(1) == Some(frame.seq) => {
                            *end = frame.seq;
                        }
                        _ => coverage.push((frame.seq, frame.seq)),
                    }
                    model.apply_recorded_event(
                        frame.seq,
                        &frame.event,
                        recorded.get(&frame.seq).copied(),
                        &frame.view_metadata(),
                    );
                }
            })
            .await?;
        incomplete |= reported_lost || last_seen < snapshot_highest;
        Ok(RetainedReplay {
            transcript: model.into_retained(),
            highest_seq: snapshot_highest,
            coverage,
            incomplete,
            history_identity: history_identity.ok_or(HttpError::Transport)?,
        })
    }

    /// `GET /api/sessions/{id}/acp/files`. Workspace file list for
    /// the composer's `@`-mention picker.
    pub async fn files(&self, session_id: &str) -> Result<FilesResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/files",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        Ok(crate::daemon::decode_json::<FilesResponse>(res).await?)
    }

    /// `POST /api/sessions/{id}/acp/prompt`.
    ///
    /// The response explicitly identifies sent, steered or queued dispatch.
    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        prompt_id: Option<&str>,
        no_revive: bool,
        origin: crate::daemon::PromptOrigin,
    ) -> Result<PromptDispatchWire, HttpError> {
        self.prompt_with_recovery(session_id, text, prompt_id, no_revive, origin, None)
            .await
    }

    pub async fn prompt_with_recovery(
        &self,
        session_id: &str,
        text: &str,
        prompt_id: Option<&str>,
        no_revive: bool,
        origin: crate::daemon::PromptOrigin,
        recovery_expected: Option<&str>,
    ) -> Result<PromptDispatchWire, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/prompt",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = PromptRequest {
            text: text.to_string(),
            attachments: Vec::new(),
            prompt_id: prompt_id.map(str::to_owned),
            no_revive,
            queued_prompt_id: None,
            recovery_expected: recovery_expected.map(str::to_owned),
        };
        let mut request = self.http.post(&url).json(&body);
        if let Some(origin) = origin.as_header_value() {
            request = request.header(crate::daemon::PromptOrigin::HEADER, origin);
        }
        let res = self.execute(request).await?;
        let res = check_status(res, session_id)?;
        Ok(crate::daemon::decode_json::<PromptDispatchWire>(res).await?)
    }

    /// Types `message` into a terminal session's pane. `no_revive` fails loud on a dead pane.
    pub async fn send_message(
        &self,
        session_id: &str,
        message: &str,
        no_revive: bool,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/send",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = serde_json::json!({ "message": message, "revive": !no_revive });
        let res = self
            .execute(self.http.post(&url).json(&body).timeout(SEND_TIMEOUT))
            .await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// Explicit composition for an existing owned terminal only; never revive or prepare a runtime.
    pub async fn send_terminal_existing(
        &self,
        session_id: &str,
        text: &str,
        recovery_expected: &str,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/send",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = serde_json::json!({
            "message": text,
            "revive": false,
            "recovery_expected": recovery_expected,
        });
        let response = self
            .execute(self.http.post(&url).json(&body).timeout(SEND_TIMEOUT))
            .await?;
        check_status(response, session_id)?;
        Ok(())
    }

    /// `GET /api/plugins/ui-state`. The daemon-wide plugin UI snapshot
    /// (host-rendered slots + notifications) the web dashboard polls; the
    /// native structured view renders the TUI-applicable subset (#2402).
    /// Global, not session-scoped, so a miss must not be classified as a
    /// session-not-found.
    pub async fn plugin_ui_state(&self) -> Result<UiSnapshot, HttpError> {
        let url = format!("{}/api/plugins/ui-state", self.request_prefix());
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_global_status(res)?;
        Ok(crate::daemon::decode_json::<UiSnapshot>(res).await?)
    }

    /// The home terminal's row. `None` when the Daemon refuses one (read-only, CityHall) or
    /// predates it.
    pub async fn home_terminal_page(&self) -> Result<Option<TerminalPage>, HttpError> {
        let url = format!("{}/api/home-terminal", self.request_prefix());
        let request = self.http.get(&url).timeout(HOME_TERMINAL_TIMEOUT);
        let res = self.execute(request).await?;
        if matches!(res.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
            return Ok(None);
        }
        let res = check_global_status(res)?;
        // An older Daemon answers an unknown path with the dashboard's page.
        let json = res
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
        if !json {
            return Ok(None);
        }
        let shells = crate::daemon::decode_json::<crate::daemon::HomeTerminals>(res).await?;
        Ok(Some(TerminalPage::home_terminal(shells.tmux_session)))
    }

    /// `GET /api/sandbox/image-status` for the configured image. `fresh` skips the cached
    /// registry check.
    /// `image` empty: the Daemon's configured default.
    pub async fn sandbox_image_status(
        &self,
        fresh: bool,
        image: &str,
    ) -> Result<SandboxImageStatus, HttpError> {
        let url = format!("{}/api/sandbox/image-status", self.request_prefix());
        let mut request = self.http.get(&url).query(&[("fresh", fresh)]);
        if !image.is_empty() {
            request = request.query(&[("image", image)]);
        }
        let res = self.execute(request).await?;
        let res = check_global_status(res)?;
        Ok(crate::daemon::decode_json(res).await?)
    }

    /// `POST /api/sandbox/image-pull`: starts `image`'s pull, or joins it; empty is the
    /// Daemon's configured default.
    pub async fn sandbox_image_pull(&self, image: &str) -> Result<SandboxPullReply, HttpError> {
        self.sandbox_pull_request("/api/sandbox/image-pull", image, None)
            .await
    }

    /// `POST /api/sandbox/image-pull/cancel`: the state `image`'s cancelled pull ended in. With
    /// `flight`, the Daemon refuses (`409 pull_replaced`) if another pull has replaced it.
    pub async fn sandbox_image_cancel(
        &self,
        image: &str,
        flight: Option<u64>,
    ) -> Result<SandboxPullReply, HttpError> {
        self.sandbox_pull_request("/api/sandbox/image-pull/cancel", image, flight)
            .await
    }

    /// `POST /api/sandbox/image-dismiss`: the Daemon keeps the dismissal, and its image status
    /// then reports the update as dismissed.
    pub async fn sandbox_image_dismiss(&self, digest: &str) -> Result<(), HttpError> {
        let url = format!("{}/api/sandbox/image-dismiss", self.request_prefix());
        let request = self
            .http
            .post(&url)
            .json(&serde_json::json!({ "digest": digest }));
        check_global_status(self.execute(request).await?)?;
        Ok(())
    }

    async fn sandbox_pull_request(
        &self,
        path: &str,
        image: &str,
        flight: Option<u64>,
    ) -> Result<SandboxPullReply, HttpError> {
        let url = format!("{}{path}", self.request_prefix());
        let mut request = self.http.post(&url);
        let mut body = serde_json::Map::new();
        if !image.is_empty() {
            body.insert("image".into(), image.into());
        }
        if let Some(flight) = flight {
            body.insert("flight".into(), flight.into());
        }
        if !body.is_empty() {
            request = request.json(&body);
        }
        let res = self.execute(request).await?;
        let res = check_global_status(res)?;
        Ok(crate::daemon::decode_json::<SandboxPullReply>(res).await?)
    }

    /// `GET /api/plugins/commands`. The daemon's active plugin commands with
    /// their keybinds and client actions. The structured view resolves plugin
    /// chords against this rather than the TUI's local registry, so a session on
    /// a remote daemon can drive plugins installed only there. Global, like
    /// `plugin_ui_state`.
    pub async fn plugin_commands(&self) -> Result<Vec<PluginCommandView>, HttpError> {
        let url = format!("{}/api/plugins/commands", self.request_prefix());
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_global_status(res)?;
        Ok(crate::daemon::decode_json::<PluginCommandsEnvelope>(res)
            .await?
            .commands)
    }

    /// `POST /api/plugins/commands/{fqid}/invoke`. Dispatch an action-less
    /// plugin command to its worker as a fire-and-forget notification (the TUI
    /// twin of the web palette's invoke). Global, like `plugin_ui_state`; the
    /// daemon validates the command and session. `fqid` has no slashes, so it
    /// is a single path segment.
    pub async fn invoke_plugin_command(
        &self,
        fqid: &str,
        session_id: &str,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/plugins/commands/{}/invoke",
            self.request_prefix(),
            path_segment(fqid)?
        );
        let body = serde_json::json!({ "session_id": session_id });
        let res = self.execute(self.http.post(&url).json(&body)).await?;
        check_global_status(res)?;
        Ok(())
    }

    /// `POST /api/plugins/{id}/enabled`. Toggling through the daemon (rather
    /// than writing config locally) lets its plugin host reconcile workers
    /// live: enabling launches the worker, disabling tears it down. Global,
    /// like `plugin_ui_state`.
    pub async fn set_plugin_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), HttpError> {
        let path = format!("/api/plugins/{}/enabled", path_segment(plugin_id)?);
        let body = serde_json::json!({ "enabled": enabled });
        self.mutate(reqwest::Method::POST, &path, Some(body))
            .await?;
        Ok(())
    }

    /// `POST /api/plugins/{id}/provider-calls/{name}`: the plugin worker's reply to its declared
    /// `provider.<name>` method.
    pub async fn call_plugin_provider(
        &self,
        plugin_id: &str,
        name: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, HttpError> {
        let path = format!(
            "/api/plugins/{}/provider-calls/{}",
            path_segment(plugin_id)?,
            path_segment(name)?
        );
        // The daemon enforces the declared timeout; this only outlasts the longest one.
        let transport =
            std::time::Duration::from_millis(aoe_plugin_api::PROVIDER_CALL_MAX_TIMEOUT_MS)
                + std::time::Duration::from_secs(10);
        let url = format!("{}{path}", self.request_prefix());
        let res = self
            .execute(self.http.post(&url).json(params).timeout(transport))
            .await?;
        if !res.status().is_success() {
            let error = status_error(&res, None, false);
            let code = match &error {
                HttpError::Server { body, .. } if !body.is_empty() => Some(body.clone()),
                _ => None,
            };
            return Err(match (brief_server_error(error, res).await, code) {
                (HttpError::Server { status, body }, Some(code)) if body != code => {
                    HttpError::Server {
                        status,
                        body: format!("{code}: {body}"),
                    }
                }
                (error, _) => error,
            });
        }
        let text = response_text(res).await?;
        serde_json::from_str(&text).map_err(|_| HttpError::Transport)
    }

    /// `POST /api/plugins/{id}/worker/restart`: the daemon reloads plugins from
    /// disk and replaces this plugin's worker after its tree changed.
    pub async fn restart_plugin_worker(&self, plugin_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/plugins/{}/worker/restart",
            self.request_prefix(),
            plugin_id
        );
        let res = self.execute_elevated(|| self.http.post(&url)).await?;
        check_global_status(res)?;
        Ok(())
    }

    /// `POST /api/suggestions/push`: adds or replaces one built-in agent
    /// suggestion. Returns its id.
    pub async fn push_suggestion(&self, body: &serde_json::Value) -> Result<String, HttpError> {
        let url = format!("{}/api/suggestions/push", self.request_prefix());
        let res = self
            .execute_elevated(|| self.http.post(&url).json(body))
            .await?;
        let res = check_global_status(res)?;
        let reply: serde_json::Value = crate::daemon::decode_json(res).await?;
        Ok(reply["id"].as_str().unwrap_or_default().to_string())
    }

    /// A config mutation on a daemon-wide endpoint, retried after a passphrase
    /// step-up. Returns the JSON body, `Null` when empty.
    pub async fn mutate(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, HttpError> {
        self.mutate_with(method, path, |request| match &body {
            Some(body) => request.json(body),
            None => request,
        })
        .await
    }

    /// Like [`mutate`](Self::mutate), with the caller shaping the request
    /// (a non-JSON body or a longer timeout).
    pub async fn mutate_with(
        &self,
        method: reqwest::Method,
        path: &str,
        shape: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<serde_json::Value, HttpError> {
        self.mutate_coded_with(method, path, shape)
            .await
            .map_err(CodedError::into_http)
    }

    pub async fn mutate_coded(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, CodedError> {
        self.mutate_coded_with(method, path, |request| match &body {
            Some(body) => request.json(body),
            None => request,
        })
        .await
    }

    pub async fn mutate_coded_within(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, CodedError> {
        self.mutate_coded_with(method, path, |request| {
            let request = request.timeout(timeout);
            match &body {
                Some(body) => request.json(body),
                None => request,
            }
        })
        .await
    }

    async fn mutate_coded_with(
        &self,
        method: reqwest::Method,
        path: &str,
        shape: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<serde_json::Value, CodedError> {
        let url = format!("{}{path}", self.request_prefix());
        let res = self
            .execute_elevated(|| shape(self.http.request(method.clone(), &url)))
            .await?;
        if !res.status().is_success() {
            let status = res.status();
            let code = crate::daemon::ApiErrorCode::from_headers(status, res.headers(), false);
            let text = match classify_code(status, code, None, false) {
                HttpError::Server { .. } => response_text(res).await.unwrap_or_default(),
                _ => String::new(),
            };
            return Err(CodedError::Api { status, code, text });
        }
        let text = response_text(res).await?;
        if text.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&text).map_err(|_| CodedError::Http(HttpError::Transport))
    }

    pub async fn cancel_host_prompt(
        &self,
        session_id: &str,
        host_prompt_intent: Option<uuid::Uuid>,
    ) -> Result<String, HttpError> {
        self.cancel_with_intent(session_id, None, host_prompt_intent)
            .await
    }

    /// `POST /api/sessions/{id}/acp/cancel`. With `if_turn_seq` the cancel
    /// applies only while that turn is live, else [`HttpError::StaleTarget`].
    /// Returns the daemon's disposition, `requested` when it names none.
    pub async fn cancel(
        &self,
        session_id: &str,
        if_turn_seq: Option<u64>,
    ) -> Result<String, HttpError> {
        self.cancel_with_intent(session_id, if_turn_seq, None).await
    }

    async fn cancel_with_intent(
        &self,
        session_id: &str,
        if_turn_seq: Option<u64>,
        host_prompt_intent: Option<uuid::Uuid>,
    ) -> Result<String, HttpError> {
        // A named cancel has its own route: a Daemon that predates it answers 404
        // instead of cancelling whatever turn is live.
        let url = match if_turn_seq {
            Some(seq) => format!(
                "{}/api/sessions/{}/acp/cancel/{seq}",
                self.request_prefix(),
                path_segment(session_id)?
            ),
            None => format!(
                "{}/api/sessions/{}/acp/cancel",
                self.request_prefix(),
                path_segment(session_id)?
            ),
        };
        let mut request = self.http.post(&url);
        if let Some(id) = host_prompt_intent {
            request = request.json(&serde_json::json!({"host_prompt_intent": id}));
        }
        let res = self.execute(request).await?;
        if res.status() == StatusCode::CONFLICT
            && crate::daemon::ApiErrorCode::from_headers(res.status(), res.headers(), false)
                == Some(crate::daemon::ApiErrorCode::StaleTarget)
        {
            let body: serde_json::Value = crate::daemon::decode_json(res).await.unwrap_or_default();
            return Err(HttpError::StaleTarget {
                turn_seq: body["turn_seq"].as_u64(),
                highest_seq: body["highest_seq"].as_u64().unwrap_or(0),
            });
        }
        if if_turn_seq.is_some() && res.status() == StatusCode::NOT_FOUND {
            return Err(HttpError::NamedCancelNotFound(session_id.to_owned()));
        }
        let res = check_status(res, session_id)?;
        let body: serde_json::Value = crate::daemon::decode_json(res).await.unwrap_or_default();
        Ok(body["disposition"]
            .as_str()
            .unwrap_or("requested")
            .to_owned())
    }

    pub async fn stop_acp_worker(
        &self,
        session_id: &str,
        body: StopAcpWorkerBody,
    ) -> Result<Option<u32>, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/stop-worker",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let res = self.execute(self.http.post(url).json(&body)).await?;
        match res.status() {
            // Older Daemons deny unknown fields before they can stop anything.
            StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::UNPROCESSABLE_ENTITY
                if body.worker_only =>
            {
                return Err(HttpError::AcpWorkerKillUnsupported);
            }
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
                return Err(HttpError::AcpWorkerStopUnsupported);
            }
            StatusCode::OK => {}
            status if !status.is_success() => {
                if crate::daemon::ApiErrorCode::from_headers(status, res.headers(), false)
                    == Some(crate::daemon::ApiErrorCode::AcpWorkerRetirementPending)
                {
                    return Err(HttpError::AcpWorkerRetirementPending);
                }
                let error = status_error(&res, None, false);
                return Err(match error {
                    HttpError::Server { status, body } => {
                        let text = crate::daemon::decode_text(res).await?;
                        HttpError::Server {
                            status,
                            body: brief_body(status, body, &text),
                        }
                    }
                    error => error,
                });
            }
            _ => return Err(crate::daemon::DaemonClientError::InvalidMutationReceipt.into()),
        }
        let receipt = crate::daemon::decode_json(res).await?;
        match receipt {
            StopAcpWorkerReceipt::Absent { session_id: ack } if ack == session_id => Ok(None),
            StopAcpWorkerReceipt::Stopped {
                session_id: ack,
                pid,
            } if ack == session_id && pid != 0 => Ok(Some(pid)),
            _ => Err(crate::daemon::DaemonClientError::InvalidMutationReceipt.into()),
        }
    }

    /// Restart or start the worker and require the Daemon's running acknowledgment.
    pub async fn restart_acp(&self, session_id: &str) -> Result<(), HttpError> {
        #[derive(serde::Deserialize)]
        struct RestartAck {
            session_id: String,
            status: String,
        }

        let url = format!(
            "{}/api/sessions/{}/acp/restart",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let request = self
            .http
            .post(&url)
            .header(
                header::CONTENT_TYPE,
                crate::acp::protocol::ACP_RESTART_CONTENT_TYPE,
            )
            .body("{}")
            .timeout(ACP_RESTART_TIMEOUT);
        let res = self.execute(request).await?;
        if res.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(HttpError::AcpRestartUnsupported);
        }
        if res.status() != StatusCode::OK {
            let error = match status_error(&res, None, false) {
                HttpError::Server { status, body } => {
                    let text = crate::daemon::decode_text(res).await?;
                    HttpError::Server {
                        status,
                        body: brief_body(status, body, &text),
                    }
                }
                error => error,
            };
            return Err(error);
        }
        let ack: RestartAck = crate::daemon::decode_json(res).await?;
        if ack.session_id != session_id || ack.status != "running" {
            return Err(crate::daemon::DaemonClientError::InvalidMutationReceipt.into());
        }
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/subagents/{child_id}/cancel`; the parent
    /// turn keeps running. A 409 means the child cannot be cancelled.
    pub async fn cancel_subagent(&self, session_id: &str, child_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/subagents/{}/cancel",
            self.request_prefix(),
            path_segment(session_id)?,
            path_segment(child_id)?
        );
        let res = self.execute(self.http.post(&url)).await?;
        if res.status() == StatusCode::CONFLICT {
            return Err(HttpError::SubagentNotCancellable);
        }
        check_status(res, session_id)?;
        Ok(())
    }

    /// `GET /api/sessions/{id}/queue`: the server-owned prompt queue, ordered
    /// by ascending `seq`. The daemon owns and drains this queue, so the native
    /// view mirrors it rather than keeping its own.
    pub async fn queue_list(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::daemon::QueuedPromptView>, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/queue",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        Ok(crate::daemon::decode_json_bounded(res, 64 * 1024 * 1024).await?)
    }

    // No `queue_enqueue` here: since Tier 3 the native view never decides to
    // queue. It POSTs every prompt to `/acp/prompt` and the daemon parks it if
    // it must, so a client-side enqueue would be a second, competing decision.
    // `POST /api/sessions/{id}/queue` still exists for the web's own paths.

    /// `PATCH /api/sessions/{id}/queue/{promptId}`: replace a queued prompt's
    /// text in place, keeping its position. The prompt id is client-minted and
    /// may be arbitrary, so it is percent-encoded to a single path segment.
    pub async fn queue_edit(
        &self,
        session_id: &str,
        prompt_id: &str,
        text: &str,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/queue/{}",
            self.request_prefix(),
            path_segment(session_id)?,
            path_segment(prompt_id)?
        );
        let body = serde_json::json!({ "text": text });
        let res = self.execute(self.http.patch(&url).json(&body)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `PATCH /api/sessions/{id}/queue`: remove the supplied row ids.
    pub async fn queue_clear(&self, session_id: &str, ids: &[&str]) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/queue",
            self.request_prefix(),
            path_segment(session_id)?
        );
        // A legacy Daemon can only clear the whole queue via DELETE.
        let body = serde_json::json!({ "remove_ids": ids });
        let res = self.execute(self.http.patch(&url).json(&body)).await?;
        if res.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(HttpError::ScopedQueueClearUnsupported);
        }
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/mode`: set the active session
    /// permission mode (an ACP `session/set_mode` round-trip). The new
    /// mode echoes back over the WebSocket as `CurrentModeChanged`;
    /// a rejection surfaces as `ModeSwitchFailed`.
    pub async fn set_mode(&self, session_id: &str, mode_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/mode",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = serde_json::json!({ "mode_id": mode_id });
        let res = self.execute(self.http.post(&url).json(&body)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// A rejection echoes over the WS as `ConfigOptionSwitchFailed`.
    pub async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/config-option",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = serde_json::json!({ "config_id": config_id, "value": value });
        let res = self.execute(self.http.post(&url).json(&body)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/enable`: switch a terminal-mode
    /// session to the structured view. The daemon tears down the tmux
    /// pane, persists `view = Structured`, and its reconciler spawns the
    /// ACP worker. Idempotent when the session is already structured.
    pub async fn acp_enable(&self, session_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/enable",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let res = self.execute(self.http.post(&url)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/disable`: switch a structured-view
    /// session back to a tmux terminal. Uses the shared transport's renewable
    /// preparation wait for sandbox preflight and terminal launch.
    /// Idempotent when the session is already terminal.
    pub async fn acp_disable(&self, session_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/disable",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let res = self.execute(self.http.post(&url)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/switch-agent`. Hands the session
    /// off to another ACP backend, keeping the transcript. Returns the
    /// daemon's response (before/switch seqs) so callers can fetch a
    /// context primer if they want a handoff recap.
    pub async fn switch_agent(
        &self,
        session_id: &str,
        target: &str,
        model: Option<&str>,
        reason: Option<&str>,
    ) -> Result<SwitchAgentResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/switch-agent",
            self.request_prefix(),
            path_segment(session_id)?
        );
        let body = SwitchAgentRequest {
            target: target.to_string(),
            model: model.map(str::to_string),
            reason: reason.map(str::to_string),
        };
        let res = self.execute(self.http.post(&url).json(&body)).await?;
        let res = check_status(res, session_id)?;
        Ok(crate::daemon::decode_json::<SwitchAgentResponse>(res).await?)
    }

    pub async fn switch_provider(
        &self,
        session_id: &str,
        provider: &str,
    ) -> Result<SwitchProviderResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/switch-provider",
            self.request_prefix(),
            path_segment(session_id)?,
        );
        let body = SwitchProviderRequest {
            provider: provider.to_owned(),
        };
        let response = self.execute(self.http.post(&url).json(&body)).await?;
        let response = check_status(response, session_id)?;
        Ok(crate::daemon::decode_json::<SwitchProviderResponse>(response).await?)
    }

    /// `POST /api/sessions/{id}/acp/approvals/{nonce}`. `option_id` names
    /// an option the TUI answered through the option picker.
    pub async fn resolve_approval(
        &self,
        session_id: &str,
        nonce: &str,
        decision: ApprovalDecisionWire,
        option_id: Option<String>,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/approvals/{}",
            self.request_prefix(),
            path_segment(session_id)?,
            path_segment(nonce)?
        );
        let body = ResolveApprovalRequest {
            decision,
            option_id,
        };
        let res = self.execute(self.http.post(&url).json(&body)).await?;
        check_resolve_status(res, session_id).await
    }

    /// `POST /api/sessions/{id}/acp/elicitations/{nonce}`. The native TUI
    /// only ever sends decline/cancel (the rich answer form is web-only),
    /// but the body is the full `ElicitationResolution` so the same client
    /// could submit answers.
    pub async fn resolve_elicitation(
        &self,
        session_id: &str,
        nonce: &str,
        resolution: &ElicitationResolution,
    ) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/elicitations/{}",
            self.request_prefix(),
            path_segment(session_id)?,
            path_segment(nonce)?
        );
        let res = self.execute(self.http.post(&url).json(resolution)).await?;
        check_resolve_status(res, session_id).await
    }

    /// Read sessions with the endpoint's bearer token or passphrase session,
    /// recovering once from a stale session or a bearer a second factor refused.
    pub async fn list_sessions(
        &self,
        state: Option<crate::session::SessionScope>,
    ) -> Result<crate::daemon::SessionsEnvelope, HttpError> {
        let may_retry = self.may_retry_with_login();
        match self.list_sessions_once(state, false).await {
            Err(HttpError::Unauthorized) if may_retry => {
                self.passphrase_session.invalidate(&self.endpoint);
                self.list_sessions_once(state, true).await
            }
            result => result,
        }
    }

    pub async fn daemon_client(&self) -> Result<crate::daemon::DaemonClient, HttpError> {
        self.daemon_client_with(false).await
    }

    /// Pick the passphrase session up front when configured; the caller will not replay a request.
    pub async fn single_attempt_daemon_client(
        &self,
    ) -> Result<crate::daemon::DaemonClient, HttpError> {
        if !passphrase_session::can_login(&self.endpoint) {
            return Ok(self.endpoint.daemon_client()?);
        }
        let endpoint = self.endpoint.clone();
        let cache = self.passphrase_session.clone();
        let cached = tokio::task::spawn_blocking(move || cache.get(&endpoint))
            .await
            .map_err(|_| HttpError::Transport)?;
        let session = match cached {
            Some(session) => session,
            None => match passphrase_session::login(&self.endpoint, &self.passphrase_session).await
            {
                Ok(session) => session,
                Err(HttpError::Server {
                    status: StatusCode::NOT_FOUND,
                    ..
                }) if self.endpoint.has_token() => {
                    return Ok(self.endpoint.daemon_client()?);
                }
                Err(error) => return Err(error),
            },
        };
        Ok(crate::daemon::DaemonClient::with_session_and_bearer(
            &self.endpoint.base_url,
            &session.cookie,
            &session.binding_secret,
            self.endpoint.bearer_token(),
        )?)
    }

    /// A later invocation may log in again. Do not replay the refused request.
    pub async fn forget_passphrase_session(&self) {
        if passphrase_session::can_login(&self.endpoint) {
            let endpoint = self.endpoint.clone();
            let cache = self.passphrase_session.clone();
            let cleanup = tokio::task::spawn_blocking(move || cache.invalidate(&endpoint));
            _ = tokio::time::timeout(std::time::Duration::from_millis(100), cleanup).await;
        }
    }

    pub async fn runtime_mutation_client(
        &self,
    ) -> Result<
        (
            crate::daemon::DaemonClient,
            crate::daemon::RuntimeInfo,
            crate::daemon::RuntimeCursor,
        ),
        HttpError,
    > {
        use crate::daemon::DaemonClientError;
        let may_login = self.may_retry_with_login();
        let client = self.daemon_client().await?;
        let (client, result) = match client.runtime_info_with_cursor().await {
            Err(DaemonClientError::Status {
                status: StatusCode::UNAUTHORIZED,
                ..
            }) if may_login => {
                self.passphrase_session.invalidate(&self.endpoint);
                let client = self.daemon_client_with(true).await?;
                let result = client.runtime_info_with_cursor().await;
                (client, result)
            }
            result => (client, result),
        };
        let (info, cursor) = result?;
        Ok((client, info, cursor))
    }

    /// Same credential order as [`Self::attach_credential`].
    async fn daemon_client_with(
        &self,
        force_session: bool,
    ) -> Result<crate::daemon::DaemonClient, HttpError> {
        let base_url = &self.endpoint.base_url;
        if let Some(unix) = self.endpoint.unix_transport() {
            return Ok(crate::daemon::DaemonClient::new_unix(unix.clone())?);
        }
        match self.credential(force_session) {
            Credential::Bearer => Ok(crate::daemon::DaemonClient::new(
                base_url,
                self.endpoint.bearer_token(),
            )?),
            Credential::None => Ok(crate::daemon::DaemonClient::new(base_url, None)?),
            Credential::Session => {
                let session = self.ensure_passphrase_session().await?;
                Ok(crate::daemon::DaemonClient::with_session(
                    base_url,
                    &session.cookie,
                    &session.binding_secret,
                )?)
            }
        }
    }

    /// `GET /api/sessions/{id}/surfaces`, retrying once after a fresh passphrase
    /// login when a cached login session comes back 401 (same as `list_sessions`).
    pub async fn session_surfaces(
        &self,
        session_id: &str,
    ) -> Result<crate::daemon::SessionSurfaces, HttpError> {
        let may_retry = self.may_retry_with_login();
        match self.session_surfaces_once(session_id, false).await {
            Err(HttpError::Unauthorized) if may_retry => {
                self.passphrase_session.invalidate(&self.endpoint);
                self.session_surfaces_once(session_id, true).await
            }
            result => result,
        }
    }

    async fn session_surfaces_once(
        &self,
        session_id: &str,
        force_session: bool,
    ) -> Result<crate::daemon::SessionSurfaces, HttpError> {
        let client = self.daemon_client_with(force_session).await?;
        client
            .session_surfaces(session_id)
            .await
            .map_err(|error| match error {
                crate::daemon::DaemonClientError::Status { status, .. }
                    if status == StatusCode::UNAUTHORIZED =>
                {
                    HttpError::Unauthorized
                }
                error => HttpError::Daemon(error),
            })
    }

    async fn list_sessions_once(
        &self,
        state: Option<crate::session::SessionScope>,
        force_session: bool,
    ) -> Result<crate::daemon::SessionsEnvelope, HttpError> {
        let client = self.daemon_client_with(force_session).await?;
        client
            .list_sessions(state)
            .await
            .map_err(|error| match error {
                crate::daemon::DaemonClientError::Status { status, .. }
                    if status == StatusCode::UNAUTHORIZED =>
                {
                    HttpError::Unauthorized
                }
                crate::daemon::DaemonClientError::Status {
                    status,
                    code: Some(code),
                    ..
                } => classify_code(status, Some(code), None, false),
                error => HttpError::Daemon(error),
            })
    }

    /// Title, resolved agent, and path roots, from the shared session list.
    pub async fn session_view_info(
        &self,
        session_id: &str,
    ) -> Result<crate::acp::session_paths::SessionViewInfo, HttpError> {
        let envelope = self.list_sessions(None).await?;
        envelope
            .sessions
            .into_iter()
            .find(|session| session.id == session_id)
            .map(crate::acp::session_paths::SessionViewInfo::from)
            .ok_or_else(|| HttpError::SessionNotFound(session_id.to_string()))
    }

    /// Context-window percentage at which the daemon wants the structured
    /// view to show its compaction reminder, or `None` when the reminder is
    /// off. Read from the daemon rather than local config on purpose: the
    /// native view can attach to a remote daemon over `AOE_DAEMON_URL`,
    /// where this host's `config.toml` describes a different install, and
    /// the daemon already resolves the active profile's value for the web
    /// dashboard. See #3253.
    pub async fn compaction_reminder(&self) -> Result<Option<u8>, HttpError> {
        /// The two `/api/about` fields the view needs.
        #[derive(serde::Deserialize)]
        struct ReminderAbout {
            acp_compaction_reminder: bool,
            acp_compaction_reminder_percent: u8,
        }
        let url = format!("{}/api/about", self.request_prefix());
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, "<about>")?;
        let about = crate::daemon::decode_json::<ReminderAbout>(res).await?;
        Ok(about
            .acp_compaction_reminder
            .then_some(about.acp_compaction_reminder_percent)
            .filter(|pct| (1..=99).contains(pct)))
    }

    /// Whether the daemon shows message times, for the same reason as
    /// [`Self::compaction_reminder`].
    pub async fn show_message_times(&self) -> Result<bool, HttpError> {
        #[derive(serde::Deserialize)]
        struct MessageTimesAbout {
            #[serde(default)]
            acp_show_message_times: bool,
        }
        let url = format!("{}/api/about", self.request_prefix());
        let response = self.execute(self.http.get(&url)).await?;
        let response = check_status(response, "<about>")?;
        let about = crate::daemon::decode_json::<MessageTimesAbout>(response).await?;
        Ok(about.acp_show_message_times)
    }

    pub async fn acp_launches(&self) -> Result<crate::acp::version_probe::AcpLaunches, HttpError> {
        let url = format!("{}/api/acp/launches", self.request_prefix());
        let response = self.execute(self.http.get(&url)).await?;
        let response = check_status(response, "<acp-launches>")?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    /// The daemon's notice display policy, for the same reason as
    /// [`Self::compaction_reminder`].
    pub async fn notice_policy(&self) -> Result<crate::session::config::NoticePolicy, HttpError> {
        #[derive(serde::Deserialize)]
        struct NoticeAbout {
            acp_notice_display: crate::session::config::NoticeDisplay,
            acp_notice_timeout_secs: u32,
        }
        let url = format!("{}/api/about", self.request_prefix());
        let response = self.execute(self.http.get(&url)).await?;
        let response = check_status(response, "<about>")?;
        let about = crate::daemon::decode_json::<NoticeAbout>(response).await?;
        Ok(crate::session::config::NoticePolicy {
            display: about.acp_notice_display,
            timeout_secs: about.acp_notice_timeout_secs,
        })
    }

    pub async fn preview_plugin_install(
        &self,
        body: &crate::daemon::InstallPreviewBody,
    ) -> Result<crate::plugin::install::InstallConsent, HttpError> {
        let url = format!("{}/api/plugins/install/preview", self.request_prefix());
        let response = check_preview_status(
            self.execute(
                self.http
                    .post(url)
                    .json(body)
                    .timeout(PLUGIN_PREVIEW_TIMEOUT),
            )
            .await?,
        )
        .await?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn install_plugin(
        &self,
        body: &crate::daemon::StartInstallBody,
    ) -> Result<crate::daemon::PluginJobAccepted, HttpError> {
        let url = format!("{}/api/plugins/install", self.request_prefix());
        let response = check_global_status(
            self.execute_elevated(|| self.http.post(&url).json(body))
                .await?,
        )?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn preview_plugin_update(
        &self,
        id: &str,
    ) -> Result<crate::plugin::install::UpdatePreview, HttpError> {
        let url = format!(
            "{}/api/plugins/{}/update/preview",
            self.request_prefix(),
            path_segment(id)?,
        );
        let response = check_preview_status(
            self.execute(self.http.get(url).timeout(PLUGIN_PREVIEW_TIMEOUT))
                .await?,
        )
        .await?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn update_plugin(
        &self,
        id: &str,
        body: &crate::daemon::ApplyUpdateBody,
    ) -> Result<crate::daemon::PluginJobAccepted, HttpError> {
        let url = format!(
            "{}/api/plugins/{}/update/apply",
            self.request_prefix(),
            path_segment(id)?,
        );
        let response = check_global_status(
            self.execute_elevated(|| self.http.post(&url).json(body))
                .await?,
        )?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn uninstall_plugin(
        &self,
        id: &str,
    ) -> Result<crate::daemon::PluginJobAccepted, HttpError> {
        let url = format!(
            "{}/api/plugins/{}/uninstall",
            self.request_prefix(),
            path_segment(id)?,
        );
        let response = check_global_status(self.execute_elevated(|| self.http.post(&url)).await?)?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn plugin_job(
        &self,
        id: &str,
    ) -> Result<crate::daemon::PluginJobResponse, HttpError> {
        let url = format!(
            "{}/api/plugins/jobs/{}",
            self.request_prefix(),
            path_segment(id)?,
        );
        let response = check_global_status(self.execute(self.http.get(url)).await?)?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    /// `GET /api/log-level`, or `PATCH` it first when `patch` is given.
    pub async fn log_level(
        &self,
        patch: Option<&serde_json::Value>,
    ) -> Result<LogFilterReply, HttpError> {
        let url = format!("{}/api/log-level", self.request_prefix());
        let builder = match patch {
            None => self.http.get(&url),
            Some(body) => self.http.patch(&url).json(body),
        };
        let res = check_global_status(self.execute(builder).await?)?;
        Ok(crate::daemon::decode_json::<LogFilterReply>(res).await?)
    }

    /// Lightweight reachability probe used by `require_daemon` (when
    /// `AOE_DAEMON_URL` is set, we fail loud before falling into raw
    /// reqwest transport errors) and `aoe serve --status` (renders
    /// remote daemon info instead of "Daemon: not running").
    ///
    /// Hits `GET /api/sessions`, the cheapest authenticated endpoint
    /// in the surface; succeeds with 200 when the daemon is up *and*
    /// the token is valid, separates "host is down" (transport error)
    /// from "auth misconfigured" (401).
    pub async fn health_check(&self) -> Result<(), HttpError> {
        let url = format!("{}/api/sessions", self.request_prefix());
        let res = self.execute(self.http.get(&url)).await?;
        check_global_status(res).map(|_| ())
    }

    /// Build, authenticate and send one request, retrying once after a fresh
    /// passphrase login when a *cached* login session comes back 401 (rotated
    /// passphrase, expired or evicted session), or when a bearer token alone is
    /// refused and a passphrase resolves (a daemon that also requires the second
    /// factor). A first-ever login failure is not retried: the credential itself
    /// is wrong, not merely stale.
    async fn execute(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, HttpError> {
        let request = builder.build()?;
        // Every body here is an in-memory JSON payload, so the retry below
        // can reuse the built request. A body that cannot be cloned (none
        // today) simply keeps the first response.
        let retry = request.try_clone();
        let may_retry = self.may_retry_with_login();
        let response = self.send_authenticated(request, false).await?;
        #[cfg(test)]
        if let Some(observer) = &self.headers_observed {
            observer
                .send(())
                .expect("test response observer remains attached");
        }
        if response.status() != StatusCode::UNAUTHORIZED || !may_retry {
            return Ok(response);
        }
        self.passphrase_session.invalidate(&self.endpoint);
        let Some(retry) = retry else {
            return Ok(response);
        };
        self.send_authenticated(retry, true).await
    }

    async fn execute_elevated(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, HttpError> {
        let response = self.execute(build()).await?;
        if self.endpoint.unix_path().is_some()
            || self.passphrase_session.get(&self.endpoint).is_none()
            || crate::daemon::ApiErrorCode::from_headers(
                response.status(),
                response.headers(),
                false,
            ) != Some(crate::daemon::ApiErrorCode::ElevationRequired)
        {
            return Ok(response);
        }
        drop(response);
        passphrase_session::elevate(&self.endpoint, &self.passphrase_session).await?;
        self.execute(build()).await
    }

    async fn send_authenticated(
        &self,
        mut request: reqwest::Request,
        force_session: bool,
    ) -> Result<reqwest::Response, HttpError> {
        self.attach_credential(&mut request, force_session).await?;
        if let Some(unix) = self.endpoint.unix_transport() {
            return Ok(unix.execute(request, None).await?);
        }
        Ok(crate::daemon::transport::execute(&self.http, request, &self.sessions_url).await?)
    }

    fn credential(&self, force_session: bool) -> Credential {
        select_credential(&self.endpoint, &self.passphrase_session, force_session)
    }

    fn may_retry_with_login(&self) -> bool {
        may_retry_with_login(&self.endpoint, &self.passphrase_session)
    }

    /// Attach the credential [`select_credential`] picks; nothing resolving
    /// (`--auth=none`) leaves the request untouched.
    async fn attach_credential(
        &self,
        request: &mut reqwest::Request,
        force_session: bool,
    ) -> Result<(), HttpError> {
        match self.credential(force_session) {
            Credential::None => return Ok(()),
            Credential::Bearer => {
                if let Some(authorization) =
                    crate::daemon::authorization_header(self.endpoint.bearer_token())?
                {
                    request
                        .headers_mut()
                        .insert(header::AUTHORIZATION, authorization);
                }
                return Ok(());
            }
            Credential::Session => {}
        }
        let session = self.ensure_passphrase_session().await?;
        request.headers_mut().insert(
            header::COOKIE,
            header::HeaderValue::from_str(&session.cookie).map_err(|_| HttpError::Transport)?,
        );
        request.headers_mut().insert(
            "x-aoe-device-binding",
            header::HeaderValue::from_str(&session.binding_secret)
                .map_err(|_| HttpError::Transport)?,
        );
        Ok(())
    }

    async fn ensure_passphrase_session(
        &self,
    ) -> Result<passphrase_session::PassphraseSession, HttpError> {
        if let Some(session) = self.passphrase_session.get(&self.endpoint) {
            return Ok(session);
        }
        passphrase_session::login(&self.endpoint, &self.passphrase_session).await
    }
}

/// Preserve reqwest's text decoding and unbounded size policy while sharing the
/// operation's original deadline, including time already spent on headers.
async fn response_text(response: reqwest::Response) -> Result<String, HttpError> {
    let Some(deadline) = crate::daemon::transport::text_body_deadline(&response) else {
        return response.text().await.map_err(HttpError::from);
    };
    tokio::time::timeout_at(deadline, response.text())
        .await
        .map_err(|_| HttpError::Daemon(crate::daemon::DaemonClientError::Timeout))?
        .map_err(HttpError::from)
}

async fn decode_replay(response: reqwest::Response) -> Result<ReplayResponse, HttpError> {
    let deadline = crate::daemon::transport::response_deadline(&response);
    decode_replay_until(response, deadline).await
}

async fn decode_replay_until(
    response: reqwest::Response,
    deadline: tokio::time::Instant,
) -> Result<ReplayResponse, HttpError> {
    use std::io::{self, BufReader};
    use tokio_util::io::{StreamReader, SyncIoBridge};
    use tokio_util::sync::CancellationToken;

    let cancellation = CancellationToken::new();
    // Dropping the caller must wake a blocking reader, not just detach its task.
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let chunks = futures_util::stream::try_unfold(
        (response, cancellation),
        move |(mut response, cancellation)| async move {
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            let chunk = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
                }
                chunk = tokio::time::timeout_at(deadline, response.chunk()) => {
                    chunk.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
                        .map_err(|error| io::Error::from(if error.is_timeout() {
                            io::ErrorKind::TimedOut
                        } else {
                            io::ErrorKind::ConnectionAborted
                        }))?
                }
            };
            Ok(chunk.map(|chunk| (chunk, (response, cancellation))))
        },
    );
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let chunks = std::pin::pin!(chunks);
        let bridge = SyncIoBridge::new_with_handle(StreamReader::new(chunks), runtime);
        serde_json::from_reader(BufReader::with_capacity(64 * 1024, bridge)).map_err(|error| {
            match error.io_error_kind() {
                Some(io::ErrorKind::TimedOut) => {
                    HttpError::Daemon(crate::daemon::DaemonClientError::Timeout)
                }
                Some(_) => HttpError::Transport,
                None => HttpError::Daemon(crate::daemon::DaemonClientError::AuthenticatedDecode),
            }
        })
    })
    .await
    .map_err(|_| HttpError::Transport)?
}

fn check_status(res: reqwest::Response, session_id: &str) -> Result<reqwest::Response, HttpError> {
    if res.status().is_success() {
        Ok(res)
    } else {
        Err(status_error(&res, Some(session_id), false))
    }
}

/// The daemon's own message reads best for config commands; the typed error
/// carries only a code. An empty 404 is an absent route: the daemon predates
/// the endpoint.
async fn brief_server_error(error: HttpError, res: reqwest::Response) -> HttpError {
    let HttpError::Server { status, body } = error else {
        return error;
    };
    let text = response_text(res).await.unwrap_or_default();
    HttpError::Server {
        status,
        body: brief_body(status, body, &text),
    }
}

fn brief_body(status: StatusCode, code_body: String, text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("message")?.as_str().map(str::to_string))
    {
        Some(message) => message,
        None if status == StatusCode::NOT_FOUND && text.trim().is_empty() => {
            "the running daemon does not support this command; restart it with `aoe serve --restart`"
                .to_string()
        }
        None if !text.trim().is_empty() => text.to_string(),
        None => code_body,
    }
}

fn cause_suffix(cause: &str) -> String {
    if cause.is_empty() {
        String::new()
    } else {
        format!("\nDaemon: {cause}")
    }
}

/// [`check_global_status`] for plugin previews: the two preview refusals keep the
/// Daemon's redacted cause, which names the real fault.
async fn check_preview_status(res: reqwest::Response) -> Result<reqwest::Response, HttpError> {
    if res.status().is_success() {
        return Ok(res);
    }
    let error = status_error(&res, None, false);
    let status = res.status();
    match error {
        HttpError::PluginPreviewFailed(_) | HttpError::PluginVersionUnpinned(_) => {
            let text = bounded_text(res).await;
            let cause = sanitize_cause(&brief_body(status, String::new(), &text));
            Err(match error {
                HttpError::PluginPreviewFailed(_) => HttpError::PluginPreviewFailed(cause),
                _ => HttpError::PluginVersionUnpinned(cause),
            })
        }
        other => Err(other),
    }
}

const CAUSE_LIMIT: usize = 1024;

/// At most `CAUSE_LIMIT` bytes of the body, within one second: a stalled or
/// oversized body must not hold up the error.
async fn bounded_text(mut res: reqwest::Response) -> String {
    let mut body = Vec::new();
    _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while body.len() < CAUSE_LIMIT {
            match res.chunk().await {
                Ok(Some(chunk)) => {
                    let room = CAUSE_LIMIT - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                _ => break,
            }
        }
    })
    .await;
    String::from_utf8_lossy(&body).into_owned()
}

/// The cause is printed to a terminal: drop control and bidi control characters.
fn sanitize_cause(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

fn check_global_status(res: reqwest::Response) -> Result<reqwest::Response, HttpError> {
    if res.status().is_success() {
        Ok(res)
    } else {
        Err(status_error(&res, None, false))
    }
}

async fn check_resolve_status(res: reqwest::Response, session_id: &str) -> Result<(), HttpError> {
    if res.status().is_success() {
        return Ok(());
    }
    let error = status_error(&res, Some(session_id), true);
    match error {
        HttpError::Server { status, body } => {
            let text = bounded_text(res).await;
            Err(HttpError::Server {
                status,
                body: sanitize_cause(&brief_body(status, body, &text)),
            })
        }
        other => Err(other),
    }
}

fn status_error(res: &reqwest::Response, session_id: Option<&str>, resolving: bool) -> HttpError {
    classify_status(res.status(), res.headers(), session_id, resolving)
}

/// Classify from the status and the one validated `AoE-Error-Code` header, never a body.
pub(super) fn classify_status(
    status: StatusCode,
    headers: &header::HeaderMap,
    session_id: Option<&str>,
    resolving: bool,
) -> HttpError {
    classify_code(
        status,
        crate::daemon::ApiErrorCode::from_headers(status, headers, resolving),
        session_id,
        resolving,
    )
}

/// [`classify_status`] for a code the shared client already validated.
fn classify_code(
    status: StatusCode,
    code: Option<crate::daemon::ApiErrorCode>,
    session_id: Option<&str>,
    resolving: bool,
) -> HttpError {
    use crate::daemon::ApiErrorCode;
    match (status, code) {
        (StatusCode::UNAUTHORIZED, _) => HttpError::Unauthorized,
        (_, Some(ApiErrorCode::ReadOnly)) => HttpError::ReadOnly,
        (_, Some(ApiErrorCode::LocalPluginSourceRequired)) => HttpError::LocalPluginSourceRequired,
        (_, Some(ApiErrorCode::PluginPreviewFailed)) => {
            HttpError::PluginPreviewFailed(String::new())
        }
        (_, Some(ApiErrorCode::PluginRecoveryRequired)) => HttpError::PluginRecoveryRequired,
        (_, Some(ApiErrorCode::PluginReservedNamespace)) => HttpError::PluginReservedNamespace,
        (_, Some(ApiErrorCode::PluginVersionUnpinned)) => {
            HttpError::PluginVersionUnpinned(String::new())
        }
        (_, Some(ApiErrorCode::PluginTreeHashMismatch)) => HttpError::PluginTreeHashMismatch,
        (_, Some(ApiErrorCode::PluginJobActive)) => HttpError::PluginJobActive,
        (_, Some(ApiErrorCode::PluginAlreadyInstalled)) => HttpError::PluginAlreadyInstalled,
        (_, Some(ApiErrorCode::NoWorker)) => HttpError::PluginWorkerNotRunning,
        (_, Some(ApiErrorCode::UnknownCommand)) => HttpError::PluginCommandNotFound,
        (_, Some(ApiErrorCode::UnknownSession)) => HttpError::PluginCommandSessionNotFound,
        (_, Some(ApiErrorCode::NoHost)) => HttpError::PluginHostNotRunning,
        (_, Some(ApiErrorCode::NoRevive)) => HttpError::RevivalRequired,
        (StatusCode::CONFLICT, Some(ApiErrorCode::RecoveryRetryRefused)) => {
            HttpError::RecoveryRetryRefused
        }
        (_, Some(ApiErrorCode::PendingTargetGone)) => HttpError::ApprovalGone,
        (_, Some(ApiErrorCode::SmartRenameSkipped)) => HttpError::SmartRenameSkipped,
        (_, Some(ApiErrorCode::SmartRenameFailed)) => HttpError::SmartRenameFailed,
        (_, Some(ApiErrorCode::SmartRenameTimeout)) => HttpError::SmartRenameTimeout,
        (StatusCode::NOT_FOUND, _) if session_id.is_some() && !resolving => {
            HttpError::SessionNotFound(session_id.unwrap().to_owned())
        }
        _ => HttpError::Server {
            status,
            body: code.map_or_else(String::new, |code| code.as_str().to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Source;
    use std::{future::Future, time::Duration};

    fn endpoint(base: &str, token: Option<&str>) -> DaemonEndpoint {
        DaemonEndpoint::new(base.to_string(), token.map(str::to_string), Source::Env)
    }

    #[test]
    fn only_a_typed_retry_conflict_confirms_that_no_input_was_sent() {
        let mut headers = header::HeaderMap::new();
        assert!(matches!(
            classify_status(StatusCode::CONFLICT, &headers, Some("session"), false),
            HttpError::Server { .. }
        ));

        let code = crate::daemon::ApiErrorCode::RecoveryRetryRefused;
        for (name, value) in code.header() {
            headers.insert(name, header::HeaderValue::from_static(value));
        }
        assert!(matches!(
            classify_status(StatusCode::CONFLICT, &headers, Some("session"), false),
            HttpError::RecoveryRetryRefused
        ));
        assert!(matches!(
            classify_status(
                StatusCode::SERVICE_UNAVAILABLE,
                &headers,
                Some("session"),
                false
            ),
            HttpError::Server { .. }
        ));
    }

    #[tokio::test]
    async fn acp_stop_worker_timeout_does_not_send_another_stop() {
        use axum::{routing::post, Router};
        let seen = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let app = Router::new().route(
            "/api/sessions/test/acp/stop-worker",
            post({
                let seen = seen.clone();
                move || async move {
                    seen.add_permits(1);
                    std::future::pending::<StatusCode>().await
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&url, None)).unwrap();
        let stop = tokio::spawn(async move {
            client
                .stop_acp_worker("test", StopAcpWorkerBody::stop(120))
                .await
        });
        seen.acquire().await.unwrap().forget();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(matches!(
            stop.await.unwrap(),
            Err(HttpError::Daemon(crate::daemon::DaemonClientError::Timeout))
        ));
        assert_eq!(seen.available_permits(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn acp_restart_waits_past_the_normal_request_deadline() {
        use axum::{routing::post, Json, Router};
        use tokio::sync::oneshot;

        let (arrived, observed) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let exchange = std::sync::Arc::new(std::sync::Mutex::new(Some((arrived, proceed))));
        let app = Router::new().route(
            "/api/sessions/test/acp/restart",
            post(move || {
                let (arrived, proceed) = exchange.lock().unwrap().take().expect("one restart");
                async move {
                    arrived.send(()).unwrap();
                    proceed.await.unwrap();
                    Json(serde_json::json!({"session_id": "test", "status": "running"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&url, None)).unwrap();
        let mut pending = tokio::spawn(async move { client.restart_acp("test").await });
        await_fixture_arrival(
            async { observed.await.expect("restart request arrived") },
            &mut pending,
        )
        .await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::time::resume();
        release.send(()).unwrap();
        pending
            .await
            .unwrap()
            .expect("slow restart is acknowledged");
        server.abort();
    }

    async fn await_fixture_arrival<T: std::fmt::Debug>(
        arrival: impl Future<Output = ()>,
        pending: &mut tokio::task::JoinHandle<T>,
    ) {
        tokio::select! {
            biased;
            () = arrival => {},
            result = pending => panic!("client completed before the expected fixture request: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("fixture request did not arrive"),
        }
    }

    #[tokio::test]
    async fn acp_switch_preparation_keeps_prefixed_routes_and_one_original_post() {
        use axum::{routing::post, Json, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        for prefix in ["", "/aoe/", "/aoe//", "/proxy/api/aoe/api"] {
            for provider in [false, true] {
                let (arrived, observed) = tokio::sync::oneshot::channel();
                let (release, proceed) = tokio::sync::oneshot::channel();
                let exchange = Arc::new(Mutex::new(Some((arrived, proceed))));
                let posts = Arc::new(AtomicUsize::new(0));
                let (duplicate, mut duplicates) = tokio::sync::mpsc::unbounded_channel();
                let operation = if provider {
                    "switch-provider"
                } else {
                    "switch-agent"
                };
                let route = format!(
                    "{}/api/sessions/test/acp/{operation}",
                    prefix.strip_suffix('/').unwrap_or(prefix)
                );
                let app = Router::new().route(&route, post({
                    let posts = posts.clone();
                    move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                        posts.fetch_add(1, Ordering::SeqCst);
                        let exchange = exchange.lock().unwrap().take();
                        if exchange.is_none() {
                            duplicate.send(()).unwrap();
                        }
                        async move {
                            let Some((arrived, proceed)) = exchange else {
                                return (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({})));
                            };
                            assert_eq!(headers["authorization"], "Bearer fixture-token");
                            assert!(headers.contains_key(aoe_daemon_client::preparation::PREPARATION_KEY_HEADER));
                            assert_eq!(body[if provider { "provider" } else { "target" }], if provider { "bedrock" } else { "codex" });
                            arrived.send(()).unwrap();
                            proceed.await.unwrap();
                            (axum::http::StatusCode::OK, Json(if provider {
                                serde_json::json!({"session_id":"test", "provider":"bedrock", "model_cleared":true, "status":"running"})
                            } else {
                                serde_json::json!({"session_id":"test", "agent":"codex", "before_seq":2, "switch_seq":3, "status":"running"})
                            }))
                        }
                    }
                }));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}{prefix}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let client = HttpClient::new(endpoint(&base, Some("fixture-token"))).unwrap();
                let mut pending = tokio::spawn(async move {
                    if provider {
                        let response = client.switch_provider("test", "bedrock").await?;
                        assert_eq!(response.provider, "bedrock");
                        assert!(response.model_cleared);
                    } else {
                        let response = client.switch_agent("test", "codex", None, None).await?;
                        assert_eq!(response.agent, "codex");
                        assert_eq!(response.switch_seq, 3);
                    }
                    Ok::<_, HttpError>(())
                });
                await_fixture_arrival(
                    async { observed.await.expect("switch request arrived") },
                    &mut pending,
                )
                .await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(16)).await;
                tokio::time::resume();
                release.send(()).unwrap();
                tokio::select! {
                    biased;
                    Some(()) = duplicates.recv() => panic!("duplicate switch POST"),
                    result = &mut pending => result.unwrap().expect("switch preparation outlives ordinary RPC budget"),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("released switch response did not arrive"),
                }
                assert!(duplicates.try_recv().is_err(), "duplicate switch POST");
                assert_eq!(posts.load(Ordering::SeqCst), 1);
                server.abort();
                _ = server.await;
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delegated_clients_preserve_double_slash_mount() {
        use axum::{routing::get, Json, Router};

        let _app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        for single_attempt in [false, true] {
            let (arrived, observed) = tokio::sync::oneshot::channel();
            let arrived = std::sync::Arc::new(std::sync::Mutex::new(Some(arrived)));
            let app = Router::new().route(
                "/aoe//api/sessions",
                get(move |headers: axum::http::HeaderMap| {
                    arrived
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap()
                        .send(headers)
                        .unwrap();
                    async { Json(serde_json::json!({"sessions": []})) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/aoe//", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = HttpClient::new(endpoint(&base, Some("fixture-token"))).unwrap();
            let mut pending = tokio::spawn(async move {
                let delegated = if single_attempt {
                    client.single_attempt_daemon_client().await.unwrap()
                } else {
                    client.daemon_client().await.unwrap()
                };
                delegated.list_sessions(None).await
            });
            await_fixture_arrival(
                async {
                    assert_eq!(
                        observed.await.expect("delegated request arrived")["authorization"],
                        "Bearer fixture-token"
                    );
                },
                &mut pending,
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), pending)
                .await
                .expect("delegated session response is bounded")
                .unwrap()
                .expect("delegated session list");
            server.abort();
            _ = server.await;
        }
    }

    #[tokio::test]
    async fn acp_body_consumers_keep_the_original_deadline_and_preparation_body_tail() {
        use axum::{
            body::{Body, Bytes},
            routing::any,
            Router,
        };
        use std::{
            convert::Infallible,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            },
        };

        for preparing in [false, true] {
            for consumer in 0..3 {
                let posts = Arc::new(AtomicUsize::new(0));
                let path = if preparing {
                    "/api/sessions/test/acp/switch-agent"
                } else {
                    "/api/fixture"
                };
                let app = Router::new().route(
                    path,
                    any({
                        let posts = posts.clone();
                        move |request: axum::http::Request<Body>| {
                            posts.fetch_add(1, Ordering::SeqCst);
                            async move {
                                assert_eq!(
                                    request.method(),
                                    if preparing {
                                        reqwest::Method::POST
                                    } else {
                                        reqwest::Method::GET
                                    }
                                );
                                assert_eq!(
                                    request.headers().contains_key(
                                        aoe_daemon_client::preparation::PREPARATION_KEY_HEADER
                                    ),
                                    preparing
                                );
                                let body = Body::from_stream(futures_util::stream::pending::<
                                    Result<Bytes, Infallible>,
                                >());
                                axum::http::Response::builder()
                                    .status(502)
                                    .body(body)
                                    .unwrap()
                            }
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let client = HttpClient::new(endpoint(&base, Some("fixture-token"))).unwrap();
                let method = if preparing {
                    reqwest::Method::POST
                } else {
                    reqwest::Method::GET
                };
                let response = client
                    .execute(client.http.request(method, format!("{base}{path}")))
                    .await
                    .unwrap();
                tokio::time::pause();
                // The independent contract is a 15-second ordinary/body-tail
                // budget, not whatever deadline the implementation returned.
                tokio::time::advance(Duration::from_secs(16)).await;
                tokio::time::timeout(Duration::from_secs(1), async move {
                    match consumer {
                        0 => {
                            let error = response_text(response).await.unwrap_err();
                            if preparing {
                                assert!(matches!(error, HttpError::Daemon(crate::daemon::DaemonClientError::Timeout)));
                            } else {
                                assert!(matches!(error, HttpError::Transport));
                            }
                        },
                        1 => assert!(matches!(crate::daemon::decode_json::<serde_json::Value>(response).await,
                            Err(crate::daemon::DaemonClientError::Timeout))),
                        2 => assert!(matches!(brief_server_error(HttpError::Server { status: StatusCode::BAD_GATEWAY, body: "fixture_code".into() }, response).await,
                            HttpError::Server { status: StatusCode::BAD_GATEWAY, body } if body == "fixture_code")),
                        _ => unreachable!(),
                    }
                }).await.expect("stalled bodies do not receive a fresh budget");
                tokio::time::resume();
                assert_eq!(posts.load(Ordering::SeqCst), 1);
                server.abort();
                _ = server.await;
            }
        }
    }

    #[tokio::test]
    async fn acp_body_coded_mutations_bound_success_and_error_bodies_without_retry() {
        use axum::{
            body::{Body, Bytes},
            routing::post,
            Router,
        };
        use std::{
            convert::Infallible,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            },
        };

        for preparing in [false, true] {
            for status in [StatusCode::OK, StatusCode::BAD_GATEWAY] {
                let posts = Arc::new(AtomicUsize::new(0));
                let path = if preparing {
                    "/api/sessions/test/acp/switch-agent"
                } else {
                    "/api/fixture"
                };
                let app = Router::new().route(
                    path,
                    post({
                        let posts = posts.clone();
                        move |headers: axum::http::HeaderMap| {
                            posts.fetch_add(1, Ordering::SeqCst);
                            async move {
                                assert_eq!(
                                    headers.contains_key(
                                        aoe_daemon_client::preparation::PREPARATION_KEY_HEADER
                                    ),
                                    preparing
                                );
                                let body = Body::from_stream(futures_util::stream::pending::<
                                    Result<Bytes, Infallible>,
                                >());
                                axum::http::Response::builder()
                                    .status(status)
                                    .body(body)
                                    .unwrap()
                            }
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut client = HttpClient::new(endpoint(&base, Some("fixture-token"))).unwrap();
                let (observed, mut headers) = tokio::sync::mpsc::unbounded_channel();
                client.headers_observed = Some(observed);
                let mut pending = tokio::spawn(async move {
                    client
                        .mutate_coded_within(
                            reqwest::Method::POST,
                            path,
                            None,
                            Duration::from_secs(15),
                        )
                        .await
                });
                // This notification comes from the actual client after the
                // transport has installed its response-body deadline.
                await_fixture_arrival(
                    async {
                        assert_eq!(headers.recv().await, Some(()));
                    },
                    &mut pending,
                )
                .await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(16)).await;
                let result = tokio::time::timeout(Duration::from_secs(1), &mut pending)
                    .await
                    .expect("actual coded mutation body honors the independent 15-second budget")
                    .unwrap();
                tokio::time::resume();
                if status.is_success() {
                    if preparing {
                        assert!(matches!(
                            result,
                            Err(CodedError::Http(HttpError::Daemon(
                                crate::daemon::DaemonClientError::Timeout
                            )))
                        ));
                    } else {
                        assert!(matches!(
                            result,
                            Err(CodedError::Http(HttpError::Transport))
                        ));
                    }
                } else {
                    assert!(
                        matches!(result, Err(CodedError::Api { status: StatusCode::BAD_GATEWAY, code: None, text }) if text.is_empty())
                    );
                }
                assert_eq!(posts.load(Ordering::SeqCst), 1);
                server.abort();
                _ = server.await;
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_text_body_unix_keeps_transport_timeout_errors() {
        for preparing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("api.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                serve_stalled_replay(stream, "{").await;
            });
            let client = HttpClient::new(crate::daemon::local_unix_endpoint(path, None)).unwrap();
            let route = if preparing {
                "/api/sessions/test/acp/switch-agent"
            } else {
                "/api/fixture"
            };
            let method = if preparing {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            };
            let response = client
                .execute(
                    client
                        .http
                        .request(method, format!("{}{route}", client.endpoint.base_url)),
                )
                .await
                .unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(16)).await;
            let result = tokio::time::timeout(Duration::from_secs(1), response_text(response))
                .await
                .expect("Unix body stream enforces its existing deadline");
            assert!(matches!(result, Err(HttpError::Transport)));
            tokio::time::resume();
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn acp_text_body_preserves_an_explicit_longer_ordinary_timeout() {
        use axum::{
            body::{Body, Bytes},
            routing::post,
            Router,
        };
        use std::{
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        let (release, proceed) = tokio::sync::oneshot::channel();
        let proceed = Arc::new(Mutex::new(Some(proceed)));
        let app = Router::new().route(
            "/api/fixture",
            post(move || {
                let proceed = proceed.lock().unwrap().take().expect("one POST");
                async move {
                    Body::from_stream(futures_util::stream::once(async move {
                        proceed.await.unwrap();
                        Ok::<_, Infallible>(Bytes::from_static(b"{\"completed\":true}"))
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&base, Some("fixture-token"))).unwrap();
        let response = client
            .execute(
                client
                    .http
                    .post(format!("{base}/api/fixture"))
                    .timeout(Duration::from_secs(60)),
            )
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(16)).await;
        tokio::time::resume();
        release.send(()).unwrap();
        assert_eq!(
            response_text(response).await.unwrap(),
            r#"{"completed":true}"#
        );
        server.abort();
        _ = server.await;
    }

    #[tokio::test]
    async fn acp_text_body_keeps_reqwest_lossy_decoding_without_a_new_cap() {
        let bytes = vec![b'a', 0xff, b'b'];
        let response = || -> reqwest::Response {
            axum::http::Response::builder()
                .header("content-type", "text/plain; charset=windows-1252")
                .body(bytes.clone())
                .unwrap()
                .into()
        };
        let expected = response().text().await.unwrap();
        assert_eq!(response_text(response()).await.unwrap(), expected);
        // Unlike the shared bounded JSON/text decoders, ACP's existing raw
        // text consumers impose no 16 MiB success-body cap.
        let bytes = vec![b'x'; 16 * 1024 * 1024 + 1];
        let response: reqwest::Response = axum::http::Response::new(bytes).into();
        let text = response_text(response).await.unwrap();
        assert_eq!(text.len(), 16 * 1024 * 1024 + 1);
    }

    /// A named cancel goes to its own route, never the unconditional one, so a
    /// Daemon without it cannot cancel the wrong turn; a stale turn maps to its
    /// own error.
    #[tokio::test]
    async fn named_cancel_uses_its_own_route_and_maps_stale_target() {
        use axum::{
            extract::Path, http::StatusCode, response::IntoResponse, routing::post, Router,
        };
        let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (plain, named) = (paths.clone(), paths.clone());
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/cancel",
                post(move || async move {
                    plain.lock().unwrap().push("plain".into());
                    (
                        StatusCode::ACCEPTED,
                        axum::Json(serde_json::json!({"disposition": "cancelling"})),
                    )
                }),
            )
            .route(
                "/api/sessions/{id}/acp/cancel/{seq}",
                post(move |Path((_, seq)): Path<(String, u64)>| async move {
                    named.lock().unwrap().push(format!("named {seq}"));
                    (
                        StatusCode::CONFLICT,
                        [("aoe-error-code", "stale_target")],
                        axum::Json(serde_json::json!({
                            "error": "stale_target", "turn_seq": 9, "highest_seq": 12
                        })),
                    )
                        .into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&base, Some("cancel-token"))).unwrap();

        assert_eq!(client.cancel("abc", None).await.unwrap(), "cancelling");
        let stale = client.cancel("abc", Some(4)).await.unwrap_err();
        assert!(matches!(
            stale,
            HttpError::StaleTarget {
                turn_seq: Some(9),
                highest_seq: 12
            }
        ));
        assert_eq!(*paths.lock().unwrap(), ["plain", "named 4"]);

        // A daemon without the named route answers 404; that is not "no such session".
        let older = Router::new().route(
            "/api/sessions/{id}/acp/cancel",
            post(|| async { StatusCode::ACCEPTED }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let older_server = tokio::spawn(async move { axum::serve(listener, older).await.unwrap() });
        let client = HttpClient::new(endpoint(&base, Some("cancel-token"))).unwrap();
        let missing = client.cancel("abc", Some(4)).await.unwrap_err();
        assert!(matches!(missing, HttpError::NamedCancelNotFound(_)));
        assert!(missing.to_string().contains("aoe serve --restart"));
        older_server.abort();
        server.abort();
    }

    #[tokio::test]
    async fn retained_client_rejects_two_successful_pages_with_distinct_identities() {
        use axum::{routing::get, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route("/api/sessions/{id}/acp/replay", get({
            let calls = Arc::clone(&calls);
            move || {
                let page = calls.fetch_add(1, Ordering::SeqCst);
                async move { axum::Json(serde_json::json!({
                    "frames": [{"session_id": "fixture", "seq": page + 1, "scope": "history_only", "event": {"AgentMessageChunk": {"text": "readable", "message_id": null}}}],
                    "lost": false, "highest_seq": 2, "lowest_seq": 1,
                    "next_cursor": page + 1, "has_more": page == 0,
                    "history_identity": if page == 0 { "first-snapshot" } else { "different-snapshot" }
                })) }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("replay-fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = client
            .replay_retained_paged("fixture", 1)
            .await
            .err()
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            matches!(error, HttpError::Server { status, .. } if status == StatusCode::CONFLICT)
        );
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "{error}");
        }
    }

    #[tokio::test]
    async fn plugin_command_refusals_explain_why_the_command_did_not_run() {
        use crate::daemon::ApiErrorCode;
        use axum::{routing::post, Router};

        for (code, message) in [
            (
                ApiErrorCode::NoWorker,
                "The command did not run: its plugin is not running. Open Manage plugins to check it.",
            ),
            (
                ApiErrorCode::UnknownCommand,
                "The command did not run: its plugin no longer offers it.",
            ),
            (
                ApiErrorCode::UnknownSession,
                "The command did not run: the session no longer exists.",
            ),
            (
                ApiErrorCode::NoHost,
                "The command did not run: plugins are not running on the daemon.",
            ),
        ] {
            let app = Router::new().route(
                "/api/plugins/commands/{fqid}/invoke",
                post(move || async move { (code.status(), code.header()) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let client = HttpClient::new(endpoint(&url, Some("fixture-token"))).unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let error = client
                .invoke_plugin_command("plugin.acme.gate.status", "s1")
                .await
                .unwrap_err();
            server.abort();
            if let Err(error) = server.await {
                assert!(error.is_cancelled(), "{error}");
            }
            assert_eq!(error.to_string(), message, "{code:?}");
        }
    }

    #[tokio::test]
    async fn plugin_provider_call_error_keeps_the_error_code_and_message() {
        use axum::{http::StatusCode, routing::post, Router};
        let app = Router::new().route(
            "/api/plugins/{id}/provider-calls/{name}",
            post(|| async {
                (
                    StatusCode::BAD_GATEWAY,
                    [(crate::daemon::ERROR_CODE_HEADER, "provider_worker_gone")],
                    axum::Json(serde_json::json!({"message": "worker exited"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = client
            .call_plugin_provider("acme.gate", "status", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, HttpError::Server { status, body }
                if *status == StatusCode::BAD_GATEWAY
                    && body == "provider_worker_gone: worker exited"),
            "{error:?}"
        );
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "{error}");
        }
    }

    #[tokio::test]
    async fn replay_rejects_incomplete_or_extra_documents_without_reflecting_payloads() {
        let valid = r#"{"frames":[],"lost":false,"highest_seq":9,"next_cursor":9}"#;
        for body in [
            valid[..valid.len() - 1].to_owned(),
            format!("{valid} secret-token"),
            format!("{valid}{valid}"),
            r#"{"frames":[],"lost":"secret-token","highest_seq":9}"#.to_owned(),
        ] {
            let response = reqwest::Response::from(axum::http::Response::new(body));
            let error = decode_replay(response).await.unwrap_err();
            assert!(matches!(
                error,
                HttpError::Daemon(crate::daemon::DaemonClientError::AuthenticatedDecode)
            ));
            assert!(!error.to_string().contains("secret-token"));
        }
        let response = reqwest::Response::from(axum::http::Response::new(format!("{valid} \n\t")));
        let replay = decode_replay(response).await.unwrap();
        assert_eq!(replay.highest_seq, 9);
        assert_eq!(replay.next_cursor, Some(9));
    }

    async fn serve_stalled_replay<S>(mut stream: S, prefix: &'static str)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut request = Vec::new();
        let mut buf = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut buf).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buf[..count]);
        }
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{prefix}",
                    prefix.len() + 64,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(
            stream.read(&mut buf).await.unwrap(),
            0,
            "decoder must close its stalled body"
        );
    }

    #[tokio::test]
    async fn replay_body_deadline_applies_to_tcp_and_unix_transports() {
        for unix in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (endpoint, server) = if unix {
                let path = dir.path().join("api.sock");
                let listener = tokio::net::UnixListener::bind(&path).unwrap();
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    serve_stalled_replay(stream, r#"{"frames":["#).await;
                });
                (crate::daemon::local_unix_endpoint(path, None), server)
            } else {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    serve_stalled_replay(stream, r#"{"frames":["#).await;
                });
                (
                    endpoint(&format!("http://{address}"), Some("secret")),
                    server,
                )
            };
            let client = HttpClient::new(endpoint).unwrap();
            let response = client
                .execute(
                    client
                        .http
                        .get(format!(
                            "{}/api/sessions/test/acp/replay?since=0",
                            client.endpoint.base_url
                        ))
                        .timeout(Duration::from_secs(30)),
                )
                .await
                .unwrap();
            // Start the body deadline once the headers have arrived, so load
            // during connect and accept cannot spend it.
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                decode_replay_until(
                    response,
                    tokio::time::Instant::now() + Duration::from_millis(100),
                ),
            )
            .await
            .expect("the deadline bounds replay");
            assert!(matches!(
                result,
                Err(HttpError::Daemon(crate::daemon::DaemonClientError::Timeout))
            ));
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn plugin_failures_use_fixed_headers_without_waiting_for_sensitive_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, code) in [
            (502, "preview_failed"),
            (502, "plugin_recovery_required"),
            (502, "plugin_reserved_namespace"),
            (502, "plugin_version_unpinned"),
            (502, "plugin_tree_hash_mismatch"),
            (409, "plugin_job_active"),
            (409, "plugin_already_installed"),
            (502, "plugin_already_installed"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream
                    .write_all(format!(
                        "HTTP/1.1 {status} Error\r\nAoE-Error-Code: {code}\r\nContent-Length: 999999999\r\n\r\nsecret-daemon-credential"
                    ).as_bytes())
                    .await
                    .unwrap();
                std::future::pending::<()>().await;
            });
            let client =
                HttpClient::new(endpoint(&format!("http://{address}"), Some("token"))).unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), async {
                if code == "plugin_job_active" {
                    client.uninstall_plugin("acme.fixture").await.err().unwrap()
                } else {
                    client
                        .preview_plugin_install(&crate::daemon::InstallPreviewBody {
                            source: "gh:acme/fixture".into(),
                            dev: false,
                        })
                        .await
                        .err()
                        .unwrap()
                }
            })
            .await;
            server.abort();
            if let Err(error) = server.await {
                assert!(error.is_cancelled(), "{error}");
            }
            let error = error.unwrap();
            match (status, code, &error) {
                (502, "preview_failed", HttpError::PluginPreviewFailed(cause)) => {
                    // The Daemon redacts its cause; a stalled body must not delay it.
                    assert_eq!(cause, "secret-daemon-credential");
                }
                (409, "plugin_job_active", HttpError::PluginJobActive)
                | (409, "plugin_already_installed", HttpError::PluginAlreadyInstalled) => {}
                (502, "plugin_already_installed", HttpError::Server { body, .. }) => {
                    assert!(body.is_empty());
                }
                // Each refusal keeps its own reason, so the Client never falls
                // back to the generic "check GitHub access" preview hint.
                (502, "plugin_recovery_required", HttpError::PluginRecoveryRequired) => {
                    assert!(error.to_string().contains(".plugin-recovery-required"));
                }
                (502, "plugin_reserved_namespace", HttpError::PluginReservedNamespace) => {
                    assert!(error.to_string().contains("reserved namespace"));
                }
                (502, "plugin_version_unpinned", HttpError::PluginVersionUnpinned(cause)) => {
                    assert!(error.to_string().contains("not pinned"));
                    assert_eq!(cause, "secret-daemon-credential");
                }
                (502, "plugin_tree_hash_mismatch", HttpError::PluginTreeHashMismatch) => {
                    assert!(error.to_string().contains("does not match its pinned"));
                }
                other => panic!("unexpected refusal classification: {other:?}"),
            }
            if !matches!(code, "preview_failed" | "plugin_version_unpinned") {
                assert!(!error.to_string().contains("secret-daemon-credential"));
            }
        }
    }

    /// The request `attach_credential` would put on the wire, headers and all.
    async fn credentialed(client: &HttpClient, url: &str) -> reqwest::Request {
        let mut request = client.http.get(url).build().unwrap();
        client.attach_credential(&mut request, false).await.unwrap();
        request
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_cached_passphrase_session_rides_as_a_cookie() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", "hunter2")]);
        let client = HttpClient::new(endpoint("http://127.0.0.1:8080", None)).unwrap();
        client
            .passphrase_session
            .set_for_test(passphrase_session::PassphraseSession {
                cookie: "aoe_session=abc123".to_string(),
                binding_secret: "the-binding-secret".to_string(),
            });

        let request = credentialed(&client, "http://127.0.0.1:8080/api/sessions").await;
        assert!(request.headers().get(header::AUTHORIZATION).is_none());
        assert_eq!(
            request.headers().get(header::COOKIE).unwrap(),
            "aoe_session=abc123"
        );
        assert_eq!(
            request.headers().get("X-Aoe-Device-Binding").unwrap(),
            "the-binding-secret"
        );
    }

    #[tokio::test]
    async fn prompt_names_its_client_in_the_origin_header() {
        use crate::daemon::PromptOrigin;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let cases = [
            (PromptOrigin::Tui, Some("tui")),
            (PromptOrigin::Cli, Some("cli")),
            (PromptOrigin::Mcp, None),
        ];
        for (origin, header) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        assert!(request.len() < 4096, "header section over 4 KiB");
                        let n = stream.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "connection closed before the headers ended");
                        request.extend_from_slice(&chunk[..n]);
                    }
                })
                .await
                .expect("timed out reading the request headers");
                stream
                    .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                String::from_utf8_lossy(&request).to_lowercase()
            });
            let client =
                HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
            let result = client.prompt("session", "hello", None, false, origin).await;
            assert!(
                matches!(result, Err(HttpError::Server { status, .. }) if status == StatusCode::INTERNAL_SERVER_ERROR)
            );
            let request = server.await.unwrap();
            let sent = request
                .lines()
                .find_map(|l| l.strip_prefix("x-aoe-prompt-origin: "))
                .map(str::to_string);
            assert_eq!(sent.as_deref(), header, "{origin:?}");
        }
    }

    #[tokio::test]
    async fn no_revive_refusal_is_typed_without_waiting_for_its_body() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (structured, expected_path) in [
            (true, "/prefix/api/sessions/session/acp/prompt"),
            (false, "/prefix/api/sessions/session/send"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut request_line = String::new();
                stream.read_line(&mut request_line).await.unwrap();
                assert_eq!(request_line, format!("POST {expected_path} HTTP/1.1\r\n"));
                stream.get_mut().write_all(b"HTTP/1.1 409 Conflict\r\nAoE-Error-Code: no_revive\r\nContent-Length: 100\r\n\r\n").await.unwrap();
                std::future::pending::<()>().await;
            });
            let client = HttpClient::new(endpoint(
                &format!("http://{address}/prefix/"),
                Some("secret"),
            ))
            .unwrap();
            let result = tokio::time::timeout(Duration::from_secs(1), async {
                if structured {
                    client
                        .prompt(
                            "session",
                            "explicit input",
                            None,
                            true,
                            crate::daemon::PromptOrigin::Cli,
                        )
                        .await
                        .map(|_| ())
                } else {
                    client
                        .send_terminal_existing("session", "explicit input", "expected")
                        .await
                }
            })
            .await;
            server.abort();
            let error = result
                .expect("classification must not wait for the stalled body")
                .unwrap_err();
            assert!(matches!(error, HttpError::RevivalRequired));
        }
    }

    #[tokio::test]
    async fn identifiers_cannot_change_the_queue_route() {
        use axum::{extract::Path, routing::patch, Json, Router};
        let app = Router::new().route(
            "/api/sessions/{session}/queue/{prompt}",
            patch(
                |Path((session, prompt)): Path<(String, String)>,
                 Json(body): Json<serde_json::Value>| async move {
                    if session == "session/child"
                        && prompt == "prompt?name#fragment%value"
                        && body["text"] == "replace"
                    {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::UNPROCESSABLE_ENTITY
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client =
            HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
        let edited = client
            .queue_edit("session/child", "prompt?name#fragment%value", "replace")
            .await;
        let traversal = client.queue_edit("..", "prompt", "replace").await;
        server.abort();
        edited.unwrap();
        assert!(matches!(
            traversal,
            Err(HttpError::Daemon(
                crate::daemon::DaemonClientError::InvalidPathSegment
            ))
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_list_logs_in_renews_once_and_fails_clearly() {
        use super::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);

        let daemon = TestDaemon::start(PASSPHRASE).await;
        let client = HttpClient::new(daemon.endpoint.clone()).unwrap();

        let info = client.session_view_info("s-1").await.unwrap();
        assert_eq!(info.title, "one");
        assert_eq!(daemon.logins(), 1);
        let requests = daemon.list_requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .0
            .as_deref()
            .is_some_and(|c| c.starts_with("aoe_session=")));
        assert!(requests[0].1.is_some());

        // Cached session is reused without another login.
        client.list_sessions(None).await.unwrap();
        assert_eq!(daemon.logins(), 1);

        // Expired session: one re-login, one retry.
        daemon.expire_session();
        client.list_sessions(None).await.unwrap();
        assert_eq!(daemon.logins(), 2);

        // Wrong passphrase: a single login attempt and a clear 401.
        let wrong = TestDaemon::start("other").await;
        let client = HttpClient::new(wrong.endpoint.clone()).unwrap();
        let error = client.list_sessions(None).await.unwrap_err();
        assert!(matches!(error, HttpError::Unauthorized), "{error}");
        assert_eq!(wrong.logins(), 1);
        assert!(!error.to_string().contains(PASSPHRASE));
    }
}
