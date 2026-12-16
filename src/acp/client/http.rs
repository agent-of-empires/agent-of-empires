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
    SwitchAgentRequest, SwitchAgentResponse, SwitchProviderRequest, SwitchProviderResponse,
};
use crate::daemon::DaemonEndpoint;
use crate::plugin::ui_state::UiSnapshot;

/// The daemon revives, waits for readiness and delivers before it answers a terminal send.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// A spawn answers only after sandbox prep, hooks (which have no deadline) and the handshake,
/// so the client waits like the dashboard Retry and the user aborts with Ctrl-C.
const SPAWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const PLUGIN_PREVIEW_TIMEOUT: std::time::Duration =
    crate::plugin::EXECUTION_BUDGET.saturating_add(std::time::Duration::from_secs(10 * 60));

/// One active plugin command as the daemon reports it (`GET
/// /api/plugins/commands`), the source of truth the structured view resolves
/// keybinds against: for a session on a remote daemon the plugin may not be
/// installed on the TUI's own machine, so its local registry cannot resolve or
/// execute it. Mirrors the server's `PluginCommandView`; only the execution
/// fields are kept.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginCommandView {
    pub fqid: String,
    pub plugin_id: String,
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
pub(crate) struct RetainedReplay {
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
    pub(crate) outcome: Option<PromptReplayOutcome>,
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
pub(crate) enum PromptReplayOutcome {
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
#[derive(Debug, Clone)]
pub struct HttpClient {
    http: reqwest::Client,
    endpoint: DaemonEndpoint,
    passphrase_session: PassphraseSessionCache,
}

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("daemon HTTP request or response failed")]
    Transport,
    #[error("structured view session {0} not found on the daemon")]
    SessionNotFound(String),
    #[error("structured view session {0} not found on the daemon, or the daemon predates cancelling a named turn; check the id or restart it with `aoe serve --restart`")]
    NamedCancelNotFound(String),
    #[error("approval already resolved")]
    ApprovalGone,
    #[error("daemon is read-only (started with --read-only); request refused")]
    ReadOnly,
    #[error("local plugin directories and --dev require a verified local Daemon Unix socket peer; remote endpoints cannot read Client paths")]
    LocalPluginSourceRequired,
    #[error("plugin preview failed; check the source, manifest, host compatibility and GitHub access on the Daemon host")]
    PluginPreviewFailed,
    #[error("plugin id uses a reserved namespace (aoe.* / agent-of-empires.*) and is not featured-verified; only a featured-verified plugin may claim one")]
    PluginReservedNamespace,
    #[error("plugin release is not pinned in this build's featured index; upgrade aoe before installing it")]
    PluginVersionUnpinned,
    #[error("plugin source tree does not match its pinned featured release; the release may have been replaced")]
    PluginTreeHashMismatch,
    #[error("another plugin operation is running; wait for its outcome and inspect the plugin state before submitting again")]
    PluginJobActive,
    #[error("plugin is already installed; run `aoe plugin update <id>` or `aoe plugin uninstall <id>` on the same Daemon endpoint")]
    PluginAlreadyInstalled,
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

impl HttpClient {
    pub fn new(endpoint: DaemonEndpoint) -> Result<Self, HttpError> {
        let url = crate::daemon::sessions_url(&endpoint.base_url)?;
        let token = endpoint.bearer_token();
        crate::daemon::authorization_header(token)?;
        let http = crate::daemon::native_http_client(&url, token.is_some())?;
        Ok(Self {
            http,
            endpoint,
            passphrase_session: PassphraseSessionCache::default(),
        })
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
            self.endpoint.base_url,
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
            "{}/api/sessions/{}/acp/replay?since={}&limit={}",
            self.endpoint.base_url,
            path_segment(session_id)?,
            since,
            limit
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        decode_replay(res).await
    }

    pub(crate) async fn replay_retained_page(
        &self,
        session_id: &str,
        since: u64,
        limit: u64,
        identity: Option<&str>,
    ) -> Result<ReplayResponse, HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/replay?since={since}&limit={limit}&view=retained",
            self.endpoint.base_url,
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
            self.endpoint.base_url,
            path_segment(session_id)?,
            before,
            limit
        );
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, session_id)?;
        decode_replay(res).await
    }

    /// Fold retained raw events once, preserving reducer state across pages.
    pub(crate) async fn replay_retained_paged(
        &self,
        session_id: &str,
        page_size: u64,
    ) -> Result<RetainedReplay, HttpError> {
        self.fold_retained(session_id, 0, page_size, ReplayKind::Retained)
            .await
    }

    /// Snapshot of events after `since`, bounded by the first page's high-water
    /// mark. Unlike [`Self::replay_retained_paged`], live appends do not abort it.
    pub(crate) async fn replay_retained_snapshot_since(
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
                    model.apply_event(frame.seq, &frame.event);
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
            self.endpoint.base_url,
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
        let url = format!(
            "{}/api/sessions/{}/acp/prompt",
            self.endpoint.base_url,
            path_segment(session_id)?
        );
        let body = PromptRequest {
            text: text.to_string(),
            attachments: Vec::new(),
            prompt_id: prompt_id.map(str::to_owned),
            no_revive,
            queued_prompt_id: None,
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
            self.endpoint.base_url,
            path_segment(session_id)?
        );
        let body = serde_json::json!({ "message": message, "revive": !no_revive });
        let res = self
            .execute(self.http.post(&url).json(&body).timeout(SEND_TIMEOUT))
            .await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `GET /api/plugins/ui-state`. The daemon-wide plugin UI snapshot
    /// (host-rendered slots + notifications) the web dashboard polls; the
    /// native structured view renders the TUI-applicable subset (#2402).
    /// Global, not session-scoped, so a miss must not be classified as a
    /// session-not-found.
    pub async fn plugin_ui_state(&self) -> Result<UiSnapshot, HttpError> {
        let url = format!("{}/api/plugins/ui-state", self.endpoint.base_url);
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_global_status(res)?;
        Ok(crate::daemon::decode_json::<UiSnapshot>(res).await?)
    }

    /// `GET /api/sandbox/image-status` for the configured image. `fresh` skips the cached
    /// registry check.
    /// `image` empty: the Daemon's configured default.
    pub async fn sandbox_image_status(
        &self,
        fresh: bool,
        image: &str,
    ) -> Result<SandboxImageStatus, HttpError> {
        let url = format!("{}/api/sandbox/image-status", self.endpoint.base_url);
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
        let url = format!("{}/api/sandbox/image-dismiss", self.endpoint.base_url);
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
        let url = format!("{}{path}", self.endpoint.base_url);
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
        let url = format!("{}/api/plugins/commands", self.endpoint.base_url);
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
            self.endpoint.base_url,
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
        let url = format!("{}{path}", self.endpoint.base_url);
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
        let text = res.text().await?;
        serde_json::from_str(&text).map_err(|_| HttpError::Transport)
    }

    /// `POST /api/plugins/{id}/worker/restart`: the daemon reloads plugins from
    /// disk and replaces this plugin's worker after its tree changed.
    pub async fn restart_plugin_worker(&self, plugin_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/plugins/{}/worker/restart",
            self.endpoint.base_url, plugin_id
        );
        let res = self.execute_elevated(|| self.http.post(&url)).await?;
        check_global_status(res)?;
        Ok(())
    }

    /// `POST /api/suggestions/push`: adds or replaces one built-in agent
    /// suggestion. Returns its id.
    pub async fn push_suggestion(&self, body: &serde_json::Value) -> Result<String, HttpError> {
        let url = format!("{}/api/suggestions/push", self.endpoint.base_url);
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
        let url = format!("{}{path}", self.endpoint.base_url);
        let res = self
            .execute_elevated(|| shape(self.http.request(method.clone(), &url)))
            .await?;
        if !res.status().is_success() {
            let status = res.status();
            let code = crate::daemon::ApiErrorCode::from_headers(status, res.headers(), false);
            let text = match classify_code(status, code, None, false) {
                HttpError::Server { .. } => res.text().await.unwrap_or_default(),
                _ => String::new(),
            };
            return Err(CodedError::Api { status, code, text });
        }
        let text = res.text().await.map_err(HttpError::from)?;
        if text.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&text).map_err(|_| CodedError::Http(HttpError::Transport))
    }

    /// `POST /api/sessions/{id}/acp/cancel`. With `if_turn_seq` the cancel
    /// applies only while that turn is live, else [`HttpError::StaleTarget`].
    /// Returns the daemon's disposition, `requested` when it names none.
    pub async fn cancel(
        &self,
        session_id: &str,
        if_turn_seq: Option<u64>,
    ) -> Result<String, HttpError> {
        // A named cancel has its own route: a Daemon that predates it answers 404
        // instead of cancelling whatever turn is live.
        let url = match if_turn_seq {
            Some(seq) => format!(
                "{}/api/sessions/{}/acp/cancel/{seq}",
                self.endpoint.base_url,
                path_segment(session_id)?
            ),
            None => format!(
                "{}/api/sessions/{}/acp/cancel",
                self.endpoint.base_url,
                path_segment(session_id)?
            ),
        };
        let res = self.execute(self.http.post(&url)).await?;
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

    /// `POST /api/sessions/{id}/acp/spawn`: start the worker, resuming the stored conversation.
    pub async fn spawn_acp(&self, session_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/spawn",
            self.endpoint.base_url,
            path_segment(session_id)?
        );
        let request = self
            .http
            .post(&url)
            .json(&serde_json::json!({}))
            .timeout(SPAWN_TIMEOUT);
        let res = self.execute(request).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/subagents/{child_id}/cancel`; the parent
    /// turn keeps running. A 409 means the child cannot be cancelled.
    pub async fn cancel_subagent(&self, session_id: &str, child_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/subagents/{}/cancel",
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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

    /// Wait for the one-shot and canonical title publication.
    pub async fn smart_rename(&self, session_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/smart-rename",
            self.endpoint.base_url,
            path_segment(session_id)?
        );
        let timeout =
            crate::daemon::deadlines::RENAME_DEADLINE + std::time::Duration::from_secs(15);
        let res = self.execute(self.http.post(&url).timeout(timeout)).await?;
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
            path_segment(session_id)?
        );
        let res = self.execute(self.http.post(&url)).await?;
        check_status(res, session_id)?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/acp/disable`: switch a structured-view
    /// session back to a tmux terminal. The daemon stops the worker and
    /// persists `view = Terminal`; the next attach spawns the pane.
    /// Idempotent when the session is already terminal.
    pub async fn acp_disable(&self, session_id: &str) -> Result<(), HttpError> {
        let url = format!(
            "{}/api/sessions/{}/acp/disable",
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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

    pub(crate) async fn daemon_client(&self) -> Result<crate::daemon::DaemonClient, HttpError> {
        self.daemon_client_with(false).await
    }

    pub(crate) async fn runtime_mutation_client(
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
        let url = format!("{}/api/about", self.endpoint.base_url);
        let res = self.execute(self.http.get(&url)).await?;
        let res = check_status(res, "<about>")?;
        let about = crate::daemon::decode_json::<ReminderAbout>(res).await?;
        Ok(about
            .acp_compaction_reminder
            .then_some(about.acp_compaction_reminder_percent)
            .filter(|pct| (1..=99).contains(pct)))
    }

    /// The daemon's notice display policy, for the same reason as
    /// [`Self::compaction_reminder`].
    pub async fn notice_policy(&self) -> Result<crate::session::config::NoticePolicy, HttpError> {
        #[derive(serde::Deserialize)]
        struct NoticeAbout {
            acp_notice_display: crate::session::config::NoticeDisplay,
            acp_notice_timeout_secs: u32,
        }
        let url = format!("{}/api/about", self.endpoint.base_url);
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
        let url = format!("{}/api/plugins/install/preview", self.endpoint.base_url);
        let response = check_global_status(
            self.execute(
                self.http
                    .post(url)
                    .json(body)
                    .timeout(PLUGIN_PREVIEW_TIMEOUT),
            )
            .await?,
        )?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn install_plugin(
        &self,
        body: &crate::daemon::StartInstallBody,
    ) -> Result<crate::daemon::PluginJobAccepted, HttpError> {
        let url = format!("{}/api/plugins/install", self.endpoint.base_url);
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
            self.endpoint.base_url,
            path_segment(id)?,
        );
        let response = check_global_status(
            self.execute(self.http.get(url).timeout(PLUGIN_PREVIEW_TIMEOUT))
                .await?,
        )?;
        Ok(crate::daemon::decode_json(response).await?)
    }

    pub async fn update_plugin(
        &self,
        id: &str,
        body: &crate::daemon::ApplyUpdateBody,
    ) -> Result<crate::daemon::PluginJobAccepted, HttpError> {
        let url = format!(
            "{}/api/plugins/{}/update/apply",
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
            self.endpoint.base_url,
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
        let url = format!("{}/api/log-level", self.endpoint.base_url);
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
        let url = format!("{}/api/sessions", self.endpoint.base_url);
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
        Ok(crate::daemon::transport::execute(&self.http, request).await?)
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
    let text = res.text().await.unwrap_or_default();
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
    let status = res.status();
    let headers = res.headers().clone();
    let text = res.text().await.unwrap_or_default();
    let code = crate::daemon::ApiErrorCode::from_headers(status, &headers, true);
    let error = classify_code(status, code, Some(session_id), true);
    // Keep the Daemon's message when it sent one, so a refused approval names why.
    match error {
        HttpError::Server { status, body } => Err(HttpError::Server {
            status,
            body: brief_body(status, body, &text),
        }),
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
        (_, Some(ApiErrorCode::PluginPreviewFailed)) => HttpError::PluginPreviewFailed,
        (_, Some(ApiErrorCode::PluginReservedNamespace)) => HttpError::PluginReservedNamespace,
        (_, Some(ApiErrorCode::PluginVersionUnpinned)) => HttpError::PluginVersionUnpinned,
        (_, Some(ApiErrorCode::PluginTreeHashMismatch)) => HttpError::PluginTreeHashMismatch,
        (_, Some(ApiErrorCode::PluginJobActive)) => HttpError::PluginJobActive,
        (_, Some(ApiErrorCode::PluginAlreadyInstalled)) => HttpError::PluginAlreadyInstalled,
        (_, Some(ApiErrorCode::NoRevive)) => HttpError::RevivalRequired,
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
    use std::time::Duration;

    fn endpoint(base: &str, token: Option<&str>) -> DaemonEndpoint {
        DaemonEndpoint::new(base.to_string(), token.map(str::to_string), Source::Env)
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
    async fn replay_streams_large_pages_and_individual_tool_rows() {
        use crate::acp::state::{Event, ToolOutputBlock};
        use axum::{middleware, response::IntoResponse, routing::get, Router};
        use futures_util::StreamExt;

        let baseline = crate::session::Instance::new("baseline", "/tmp");
        let large = crate::session::Instance::new("large", "/tmp");
        let baseline_id = baseline.id.clone();
        let large_id = large.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![baseline, large]);
        let text = format!("{}end-🦀", "x".repeat(384 * 1024));
        for seq in 1..=64 {
            state
                .acp_event_store
                .record(
                    &baseline_id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: text.clone(),
                        message_id: None,
                    },
                )
                .unwrap();
        }
        state
            .acp_event_store
            .record(
                &baseline_id,
                65,
                &Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            )
            .unwrap();
        let content = format!("{}tool-tail-🦀", "y".repeat(17 * 1024 * 1024));
        let output = vec![ToolOutputBlock::Text {
            text: "structured output".into(),
        }];
        let completed_at = crate::time::Timestamp::from_unix_secs(1_700_000_000).unwrap();
        state
            .acp_event_store
            .record(
                &large_id,
                1,
                &Event::ToolCallCompleted {
                    tool_call_id: "tool".into(),
                    is_error: false,
                    content: content.clone(),
                    output: output.clone(),
                    completed_at,
                    async_subagent: false,
                },
            )
            .unwrap();

        for chunked in [false, true] {
            let mut app = Router::new()
                .route(
                    "/api/sessions/{id}/acp/replay",
                    get(crate::server::api::acp_replay),
                )
                .with_state(state.clone());
            if chunked {
                app = app.layer(middleware::map_response(
                    |response: axum::response::Response| async {
                        let (mut parts, body) = response.into_parts();
                        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                        let chunks = body.into_data_stream().flat_map(|chunk| {
                            let chunks: Vec<_> = match chunk {
                                Ok(bytes) => (0..bytes.len())
                                    .step_by(16 * 1024)
                                    .map(|start| {
                                        Ok(bytes.slice(start..(start + 16 * 1024).min(bytes.len())))
                                    })
                                    .collect(),
                                Err(error) => vec![Err(error)],
                            };
                            futures_util::stream::iter(chunks)
                        });
                        axum::response::Response::from_parts(
                            parts,
                            axum::body::Body::from_stream(chunks),
                        )
                        .into_response()
                    },
                ));
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let client =
                HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();

            let probe = client.replay(&baseline_id, 0).await.unwrap();
            assert_eq!(probe.frames.len(), 65);
            assert_eq!(probe.highest_seq, 65);
            drop(probe);
            let replay = client.replay_paged(&baseline_id, 0, 64).await.unwrap();
            assert!(!replay.lost);
            assert_eq!(replay.lowest_seq, Some(1));
            assert_eq!(replay.highest_seq, 65);
            assert_eq!(replay.frames.len(), 65);
            for (index, frame) in replay.frames[..64].iter().enumerate() {
                assert_eq!(frame.session_id, baseline_id);
                assert_eq!(frame.seq, index as u64 + 1);
                let Event::AgentMessageChunk { text: actual, .. } = &*frame.event else {
                    panic!("expected message frame");
                };
                assert_eq!(actual, &text);
            }
            assert_eq!(replay.frames[64].seq, 65);
            assert!(
                matches!(&*replay.frames[64].event, Event::Stopped { reason, .. } if reason == "prompt_complete")
            );
            drop(replay);
            let replay = client.replay_page(&large_id, 0, 1).await.unwrap();
            assert_eq!(replay.frames.len(), 1);
            assert_eq!(replay.frames[0].seq, 1);
            assert_eq!(replay.next_cursor, Some(1));
            let Event::ToolCallCompleted {
                tool_call_id,
                is_error,
                content: actual,
                output: actual_output,
                completed_at: actual_time,
                async_subagent,
            } = &*replay.frames[0].event
            else {
                panic!("expected completed tool");
            };
            assert_eq!(tool_call_id, "tool");
            assert!(!is_error);
            assert_eq!(actual, &content);
            assert_eq!(actual_output, &output);
            assert_eq!(*actual_time, completed_at);
            assert!(!async_subagent);
            drop(replay);
            let response = client
                .execute(client.http.get(format!(
                    "http://{address}/api/sessions/{baseline_id}/acp/replay?since=0&limit=64"
                )))
                .await
                .unwrap();
            if chunked {
                assert_eq!(response.content_length(), None);
            } else {
                assert!(response.content_length().unwrap() > 16 * 1024 * 1024);
            }
            let error = crate::daemon::decode_json::<ReplayResponse>(response)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                crate::daemon::DaemonClientError::ResponseTooLarge { .. }
            ));
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn spawn_acp_posts_an_empty_json_object() {
        use axum::{routing::post, Router};
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new().route(
            "/api/sessions/{id}/acp/spawn",
            post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(body);
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&base, Some("spawn-token"))).unwrap();
        client.spawn_acp("abc").await.unwrap();
        assert_eq!(rx.await.unwrap(), serde_json::json!({}));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn spawn_acp_waits_past_the_default_transport_timeout() {
        use axum::{routing::post, Router};
        let app = Router::new().route(
            "/api/sessions/{id}/acp/spawn",
            post(|| async { tokio::time::sleep(Duration::from_secs(16)).await }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint(&base, Some("spawn-token"))).unwrap();
        client.spawn_acp("abc").await.unwrap();
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn retained_replay_preserves_reducer_state_across_pages() {
        use crate::acp::{
            approvals::Nonce,
            elicitations::Elicitation,
            state::{Event, ToolCall},
            transcript::TranscriptRowKind,
        };
        use axum::{routing::get, Router};
        let inst = crate::session::Instance::new("retained state", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
        let completed = |tool_call_id: &str| Event::ToolCallCompleted {
            tool_call_id: tool_call_id.into(),
            is_error: false,
            content: String::new(),
            output: Vec::new(),
            completed_at: at,
            async_subagent: false,
        };
        let events = [
            Event::AgentMessageChunk {
                text: "first".into(),
                message_id: Some("a".into()),
            },
            Event::AgentMessageChunk {
                text: " continuation".into(),
                message_id: Some("a".into()),
            },
            Event::AgentMessageChunk {
                text: "second".into(),
                message_id: Some("b".into()),
            },
            Event::ToolCallContent {
                tool_call_id: "output".into(),
                content: "retained output".into(),
            },
            completed("output"),
            Event::ToolCallStarted {
                tool_call: ToolCall {
                    id: "question".into(),
                    name: "Ask".into(),
                    kind: "execute".into(),
                    args_preview: "{}".into(),
                    prompt: None,
                    started_at: at,
                    parent_tool_call_id: None,
                    memory_recall: None,
                    diffs: Vec::new(),
                },
            },
            Event::ElicitationRequested {
                elicitation: Elicitation {
                    nonce: Nonce(uuid::Uuid::new_v4().to_string()),
                    message: "Pick one".into(),
                    title: None,
                    description: None,
                    tool_call_id: Some("question".into()),
                    kind: crate::acp::elicitations::ElicitationKind::Form {
                        questions: Vec::new(),
                    },
                    requested_at: at,
                    resolved: None,
                },
            },
            completed("question"),
            Event::ToolCallContent {
                tool_call_id: "orphan".into(),
                content: "old orphan output".into(),
            },
            Event::ToolCallContent {
                tool_call_id: "orphan".into(),
                content: "latest orphan output".into(),
            },
        ];
        for (index, event) in events.iter().enumerate() {
            state
                .acp_event_store
                .record(&id, index as u64 + 1, event)
                .unwrap();
        }
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("replay-fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for size in [1, 2, 8] {
            let snapshot = client.replay_retained_paged(&id, size).await.unwrap();
            let rows = snapshot.transcript.rows;
            assert!(!snapshot.incomplete);
            let messages: Vec<_> = rows
                .iter()
                .filter(|row| row.kind == TranscriptRowKind::Message)
                .collect();
            assert_eq!(
                messages
                    .iter()
                    .map(|row| row.text.as_str())
                    .collect::<Vec<_>>(),
                ["first", " continuation", "second"]
            );
            assert_eq!(messages[0].group_id, messages[1].group_id);
            assert_ne!(
                messages[1].group_id, messages[2].group_id,
                "page size {size}"
            );
            let output = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::ToolComplete)
                .unwrap();
            assert_eq!(output.text, "retained output");
            assert!(!rows
                .iter()
                .any(|row| row.tool_call_id.as_deref() == Some("question")));
            assert_eq!(
                snapshot
                    .transcript
                    .unfinished_outputs
                    .iter()
                    .map(|output| (output.tool_call_id.as_str(), output.text.as_str()))
                    .collect::<Vec<_>>(),
                [("orphan", "latest orphan output")]
            );
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn retained_endpoint_returns_raw_conflict_for_stale_identity() {
        use crate::acp::state::Event;
        use axum::{routing::get, Router};
        let instance = crate::session::Instance::new("stale retained identity", "/tmp");
        let id = instance.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![instance]);
        state
            .acp_event_store
            .record(&id, 1, &Event::ThinkingStarted)
            .unwrap();
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/api/sessions/{id}/acp/replay",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::new();
        let initial: serde_json::Value = http
            .get(&url)
            .query(&[("view", "retained")])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        state
            .acp_event_store
            .record(&id, 2, &Event::ThinkingEnded)
            .unwrap();
        let response = http
            .get(&url)
            .query(&[
                ("view", "retained"),
                (
                    "history_identity",
                    initial["history_identity"].as_str().unwrap(),
                ),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        server.abort();
        let _ = server.await;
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
                    "frames": [{"session_id": "fixture", "seq": page + 1, "event": {"AgentMessageChunk": {"text": "readable", "message_id": null}}}],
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
        let _ = server.await;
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
        let _ = server.await;
    }

    #[tokio::test]
    async fn retained_replay_rejects_content_changes_during_pagination() {
        use crate::acp::{protocol::ReplayQuery, state::Event};
        use axum::{
            extract::{Path, Query, State},
            routing::get,
            Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let inst = crate::session::Instance::new("concurrent retained output", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        for seq in 1..=3 {
            state
                .acp_event_store
                .record(
                    &id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: format!("retained-{seq}\n\n"),
                        message_id: None,
                    },
                )
                .unwrap();
        }
        let appended = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get({
                    let appended = appended.clone();
                    move |State(state): State<Arc<crate::server::AppState>>,
                          Path(id): Path<String>,
                          Query(q): Query<ReplayQuery>| {
                        let appended = appended.clone();
                        async move {
                            if q.since == 2 && !appended.swap(true, Ordering::SeqCst) {
                                state
                                    .acp_event_store
                                    .record(
                                        &id,
                                        4,
                                        &Event::AgentMessageChunk {
                                            text: "retained-4".into(),
                                            message_id: None,
                                        },
                                    )
                                    .unwrap();
                            }
                            crate::server::api::acp_replay(State(state), Path(id), Query(q)).await
                        }
                    }
                }),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("replay-fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = client.replay_retained_paged(&id, 2).await.unwrap_err();
        assert!(appended.load(Ordering::SeqCst));
        assert!(
            matches!(error, HttpError::Server { status, .. } if status == StatusCode::CONFLICT)
        );
        let next = client.replay_retained_paged(&id, 2).await.unwrap();
        assert_eq!(next.highest_seq, 4);
        assert!(next
            .transcript
            .rows
            .iter()
            .any(|row| row.text.contains("retained-4")));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn retained_snapshot_tolerates_appends_and_stays_inside_the_first_high_water_mark() {
        use crate::acp::{protocol::ReplayQuery, state::Event};
        use axum::{
            extract::{Path, Query, State},
            routing::get,
            Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let inst = crate::session::Instance::new("append tolerant snapshot", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let chunk = |text: String| Event::AgentMessageChunk {
            text,
            message_id: None,
        };
        for seq in 1..=3 {
            state
                .acp_event_store
                .record(&id, seq, &chunk(format!("retained-{seq}\n\n")))
                .unwrap();
        }
        let appended = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get({
                    let appended = appended.clone();
                    move |State(state): State<Arc<crate::server::AppState>>,
                          Path(id): Path<String>,
                          Query(q): Query<ReplayQuery>| {
                        let appended = appended.clone();
                        async move {
                            if q.since == 2 && !appended.swap(true, Ordering::SeqCst) {
                                state
                                    .acp_event_store
                                    .record(&id, 4, &chunk("retained-4".into()))
                                    .unwrap();
                            }
                            crate::server::api::acp_replay(State(state), Path(id), Query(q)).await
                        }
                    }
                }),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("replay-fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let snapshot = client
            .replay_retained_snapshot_since(&id, 0, 2)
            .await
            .unwrap();
        assert!(appended.load(Ordering::SeqCst));
        assert_eq!(snapshot.highest_seq, 3);
        assert!(!snapshot.incomplete);
        let text: String = snapshot
            .transcript
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect();
        assert!(text.contains("retained-3"), "{text}");
        assert!(!text.contains("retained-4"), "{text}");
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn retained_replay_marks_pinned_sequence_gaps() {
        use crate::acp::{event_store::EventStore, state::Event};
        use axum::{routing::get, Router};
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(EventStore::open(&dir.path().join("events.db"), 3).unwrap());
        let inst = crate::session::Instance::new("pinned metadata", "/tmp");
        let id = inst.id.clone();
        store
            .record(
                &id,
                1,
                &Event::AvailableCommandsUpdated {
                    commands: Vec::new(),
                },
            )
            .unwrap();
        for seq in 2..=20 {
            store
                .record(
                    &id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: format!("message-{seq}"),
                        message_id: None,
                    },
                )
                .unwrap();
        }
        assert_eq!(
            store
                .replay_from(&id, 0)
                .iter()
                .map(|(seq, _)| *seq)
                .collect::<Vec<_>>(),
            [1, 18, 19, 20]
        );
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![inst],
            Vec::new(),
            Vec::new(),
            None,
            Some(store),
            |_| {},
            std::convert::identity,
        );
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HttpClient::new(endpoint(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("replay-fixture-token"),
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for size in [1, 2, 10] {
            let replay = client.replay_retained_paged(&id, size).await.unwrap();
            let rows = replay.transcript.rows;
            assert!(replay.incomplete, "page size {size}");
            assert_eq!(
                rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
                ["message-18", "message-19", "message-20"]
            );
        }
        server.abort();
        let _ = server.await;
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

    struct ObservedBody {
        prefix: Option<axum::body::Bytes>,
        waiting: Option<tokio::sync::oneshot::Sender<()>>,
        dropped: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Drop for ObservedBody {
        fn drop(&mut self) {
            if let Some(dropped) = self.dropped.take() {
                let _ = dropped.send(());
            }
        }
    }

    fn stalled_replay_body(
        prefix: &'static str,
    ) -> (
        reqwest::Response,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (waiting_tx, waiting) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped) = tokio::sync::oneshot::channel();
        let mut body = ObservedBody {
            prefix: Some(axum::body::Bytes::from_static(prefix.as_bytes())),
            waiting: Some(waiting_tx),
            dropped: Some(dropped_tx),
        };
        let stream = futures_util::stream::poll_fn(move |_| {
            if let Some(prefix) = body.prefix.take() {
                return std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(prefix)));
            }
            if let Some(waiting) = body.waiting.take() {
                let _ = waiting.send(());
            }
            std::task::Poll::Pending
        });
        (
            reqwest::Response::from(axum::http::Response::new(reqwest::Body::wrap_stream(
                stream,
            ))),
            waiting,
            dropped,
        )
    }

    #[tokio::test]
    async fn replay_body_deadline_covers_incomplete_json_and_trailing_whitespace() {
        for prefix in [
            r#"{"frames":["#,
            "{\"frames\":[],\"lost\":false,\"highest_seq\":9} \n\t",
        ] {
            let (response, waiting, dropped) = stalled_replay_body(prefix);
            let decoder = tokio::spawn(decode_replay_until(
                response,
                tokio::time::Instant::now() + Duration::from_secs(1),
            ));
            tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .unwrap()
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), decoder)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(matches!(
                error,
                HttpError::Daemon(crate::daemon::DaemonClientError::Timeout)
            ));
            tokio::time::timeout(Duration::from_secs(2), dropped)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn cancelling_replay_releases_the_blocking_body_reader() {
        let (response, waiting, dropped) = stalled_replay_body(r#"{"frames":["#);
        let decoder = tokio::spawn(decode_replay(response));
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap();
        decoder.abort();
        assert!(decoder.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), dropped)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn replay_body_transport_errors_are_redacted() {
        let stream = futures_util::stream::iter([
            Ok(axum::body::Bytes::from_static(br#"{"frames":["#)),
            Err(std::io::Error::other("secret-token")),
        ]);
        let response = reqwest::Response::from(axum::http::Response::new(
            reqwest::Body::wrap_stream(stream),
        ));
        let error = decode_replay(response).await.unwrap_err();
        assert!(matches!(error, HttpError::Transport));
        assert!(!error.to_string().contains("secret-token"));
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
    async fn authenticated_refusal_does_not_read_a_stalled_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let read = stream.read(&mut request).await.unwrap();
            assert!(read > 0, "the client must send its request");
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nAoE-Error-Code: read_only\r\nContent-Length: 100\r\n\r\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let client =
            HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), client.health_check()).await;
        server.abort();
        assert!(matches!(result.unwrap(), Err(HttpError::ReadOnly)));
    }

    #[tokio::test]
    async fn a_coded_mutation_refusal_does_not_read_a_stalled_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let read = stream.read(&mut request).await.unwrap();
            assert!(read > 0, "the client must send its request");
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nAoE-Error-Code: read_only\r\nContent-Length: 100\r\n\r\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let client =
            HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            client.mutate_coded(reqwest::Method::POST, "/api/x", None),
        )
        .await;
        server.abort();
        assert!(matches!(
            result.unwrap(),
            Err(CodedError::Api {
                code: Some(crate::daemon::ApiErrorCode::ReadOnly),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn smart_rename_reports_fixed_errors_without_reflecting_daemon_content() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, code) in [
            (409, "smart_rename_skipped"),
            (502, "smart_rename_failed"),
            (504, "smart_rename_timeout"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let headers = format!(
                    "HTTP/1.1 {status} Error\r\nAoE-Error-Code: {code}\r\nContent-Length: 100\r\n\r\n"
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream
                    .write_all(b"secret-provider-credential")
                    .await
                    .unwrap();
                std::future::pending::<()>().await;
            });
            let client =
                HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
            let result =
                tokio::time::timeout(Duration::from_secs(1), client.smart_rename("session")).await;
            server.abort();
            let error = result.unwrap().unwrap_err();
            assert!(matches!(
                (status, &error),
                (409, HttpError::SmartRenameSkipped)
                    | (502, HttpError::SmartRenameFailed)
                    | (504, HttpError::SmartRenameTimeout)
            ));
            assert!(!error.to_string().contains("secret-provider-credential"));
        }
    }

    #[tokio::test]
    async fn plugin_previews_outlive_an_elapsed_general_http_budget() {
        use axum::{body::Bytes, routing::get, Router};
        use std::sync::Arc;
        use tokio::sync::{oneshot, Mutex, Notify};

        for install in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (started, accepted) = oneshot::channel();
            let (release, resume) = oneshot::channel();
            let preview = Arc::new(Mutex::new(Some((started, resume))));
            let health = Arc::new(Notify::new());
            let health_handler = health.clone();
            let app = Router::new()
                .route(
                    "/api/sessions",
                    get(move || {
                        let health = health_handler.clone();
                        async move {
                            health.notified().await;
                            StatusCode::OK
                        }
                    }),
                )
                .fallback(move |_: Bytes| {
                    let preview = preview.clone();
                    async move {
                        let (started, resume) = preview.lock().await.take().unwrap();
                        started.send(()).unwrap();
                        let _ = resume.await;
                        (
                            StatusCode::BAD_GATEWAY,
                            [("AoE-Error-Code", "preview_failed")],
                        )
                    }
                });
            let (shutdown, stopped) = oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = stopped.await;
                    })
                    .await
                    .unwrap();
            });
            let mut client =
                HttpClient::new(endpoint(&format!("http://{address}"), Some("token"))).unwrap();
            client.http = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_millis(200))
                .build()
                .unwrap();
            let request_client = client.clone();
            let request = tokio::spawn(async move {
                if install {
                    request_client
                        .preview_plugin_install(&crate::daemon::InstallPreviewBody {
                            source: "gh:acme/fixture".into(),
                            dev: false,
                        })
                        .await
                        .map(|_| ())
                } else {
                    request_client
                        .preview_plugin_update("acme.fixture")
                        .await
                        .map(|_| ())
                }
            });
            accepted.await.unwrap();
            let ordinary = client.health_check().await;
            health.notify_one();
            let _ = release.send(());
            let preview = request.await.unwrap();
            let _ = shutdown.send(());
            server.await.unwrap();
            assert!(
                matches!(
                    ordinary,
                    Err(HttpError::Daemon(crate::daemon::DaemonClientError::Timeout))
                ),
                "{ordinary:?}"
            );
            assert!(
                matches!(preview, Err(HttpError::PluginPreviewFailed)),
                "{preview:?}"
            );
        }
    }

    #[tokio::test]
    async fn plugin_failures_use_fixed_headers_without_waiting_for_sensitive_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, code) in [
            (502, "preview_failed"),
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
            let _ = server.await;
            let error = error.unwrap();
            match (status, code, &error) {
                (502, "preview_failed", HttpError::PluginPreviewFailed)
                | (409, "plugin_job_active", HttpError::PluginJobActive)
                | (409, "plugin_already_installed", HttpError::PluginAlreadyInstalled) => {}
                (502, "plugin_already_installed", HttpError::Server { body, .. }) => {
                    assert!(body.is_empty());
                }
                // Each refusal keeps its own reason, so the Client never falls
                // back to the generic "check GitHub access" preview hint.
                (502, "plugin_reserved_namespace", HttpError::PluginReservedNamespace) => {
                    assert!(error.to_string().contains("reserved namespace"));
                }
                (502, "plugin_version_unpinned", HttpError::PluginVersionUnpinned) => {
                    assert!(error.to_string().contains("not pinned"));
                }
                (502, "plugin_tree_hash_mismatch", HttpError::PluginTreeHashMismatch) => {
                    assert!(error.to_string().contains("does not match its pinned"));
                }
                other => panic!("unexpected refusal classification: {other:?}"),
            }
            assert!(!error.to_string().contains("secret-daemon-credential"));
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
    async fn no_credential_without_token_or_passphrase() {
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        let client = HttpClient::new(endpoint("http://127.0.0.1:8080", None)).unwrap();
        let request = credentialed(&client, "http://127.0.0.1:8080/api/sessions").await;
        assert!(request.headers().get(header::AUTHORIZATION).is_none());
        assert!(request.headers().get(header::COOKIE).is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_bearer_token_wins_over_a_passphrase() {
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", "hunter2")]);
        let client = HttpClient::new(endpoint("http://127.0.0.1:8080", Some("tok"))).unwrap();

        let request = credentialed(&client, "http://127.0.0.1:8080/api/sessions").await;
        assert_eq!(
            request.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer tok"
        );
        assert!(request.headers().get(header::COOKIE).is_none());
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
            let _ = client.prompt("session", "hello", None, false, origin).await;
            let request = server.await.unwrap();
            let sent = request
                .lines()
                .find_map(|l| l.strip_prefix("x-aoe-prompt-origin: "))
                .map(str::to_string);
            assert_eq!(sent.as_deref(), header, "{origin:?}");
        }
    }

    #[tokio::test]
    async fn no_revive_refusal_explains_the_conflict_without_reading_its_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream.write_all(b"HTTP/1.1 409 Conflict\r\nAoE-Error-Code: no_revive\r\nContent-Length: 100\r\n\r\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let client =
            HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            client.prompt(
                "session",
                "hello",
                None,
                true,
                crate::daemon::PromptOrigin::Cli,
            ),
        )
        .await;
        server.abort();
        let error = result
            .expect("classification must not wait for the stalled body")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("reviving the session is required"),
            "{error}"
        );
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
    async fn log_level_reads_and_patches_without_surfacing_an_error_body() {
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        use axum::{response::IntoResponse, routing::get, Json, Router};
        let app = Router::new().route(
            "/api/log-level",
            get(|| async {
                Json(serde_json::json!({
                    "current": "info", "reloadable": true, "ephemeral": true
                }))
            })
            .patch(|Json(body): Json<serde_json::Value>| async move {
                if body["filter"] == "bad" {
                    return (StatusCode::BAD_REQUEST, "secret-token echoed").into_response();
                }
                Json(serde_json::json!({
                    "previous": "info", "current": "debug", "ephemeral": true
                }))
                .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = HttpClient::new(endpoint(&format!("http://{address}"), None)).unwrap();
        let read = client.log_level(None).await.unwrap();
        let patched = client
            .log_level(Some(&serde_json::json!({ "level": "debug" })))
            .await
            .unwrap();
        let rejected = client
            .log_level(Some(&serde_json::json!({ "filter": "bad" })))
            .await
            .unwrap_err();
        server.abort();
        assert_eq!(read.reloadable, Some(true));
        assert_eq!(patched.previous.as_deref(), Some("info"));
        assert!(!rejected.to_string().contains("secret-token"));
    }

    /// Against the real router, a bearer alone is refused on a token-plus-passphrase
    /// daemon, and the fallback login must itself carry the bearer.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_bearer_falls_back_to_a_passphrase_login_on_a_real_router() {
        use crate::server::test_support;
        let mut _env = test_support::RuntimeEnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        _env.bind(dir.path());
        let phrase = "http client second factor";
        let token = "b".repeat(64);
        let _phrase =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
        let mut row = crate::session::Instance::new("Original", "/tmp/isolated-pin");
        row.source_profile = "main".into();
        let storage = crate::session::Storage::new_unwatched("main").unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let state = test_support::build_test_app_state_with_policy_configured(
            vec![row],
            vec!["127.0.0.1".into()],
            Vec::new(),
            Some(token.clone()),
            |state| {
                state.login_manager =
                    std::sync::Arc::new(crate::server::login::LoginManager::new(Some(phrase)));
            },
        );
        test_support::refresh_canonical_metadata_for_test(&state).await;
        storage
            .update(|rows, _| {
                rows[0].title = "Renamed on disk".into();
                Ok(())
            })
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = test_support::build_router_for_test(state.clone());
        let shutdown = state.shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
        });
        let client = HttpClient::new(endpoint(&base, Some(&token))).unwrap();
        // Listing recovers from the refused bearer, then reuses the cached login.
        client.list_sessions(None).await.unwrap();
        client.list_sessions(None).await.unwrap();
        client.health_check().await.unwrap();
        assert_eq!(
            state.login_manager.device_snapshot(None).await.len(),
            1,
            "one login, then the cached session"
        );
        client.passphrase_session.invalidate(&client.endpoint);
        use crate::daemon::{DaemonClientError, SessionLookupError, UpdatePinBody};
        let (daemon, _, before) = client.runtime_mutation_client().await.unwrap();
        let selection = |selector: &str, select_pinned| UpdatePinBody::Scoped {
            profile: "main".into(),
            selector: selector.into(),
            select_pinned,
        };
        assert!(matches!(
            daemon
                .set_pin_by_selector(&selection("Original", true), &before)
                .await,
            Err(DaemonClientError::PinSelection(
                SessionLookupError::NotFound
            ))
        ));
        for pinned in [true, false, false] {
            let (_, before) = daemon.runtime_info_with_cursor().await.unwrap();
            let outcome = daemon
                .set_pin_by_selector(&selection("Renamed on disk", pinned), &before)
                .await
                .unwrap();
            assert_eq!(outcome.title, "Renamed on disk");
            assert_eq!(storage.load().unwrap()[0].is_pinned(), pinned);
        }
        state.shutdown.cancel();
        server.await.unwrap();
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

    /// A refusal's validated code survives the listing path, while a missing,
    /// unknown or status-inconsistent header stays generic. The body never ends, so
    /// reading it would hang.
    #[tokio::test]
    async fn session_list_classifies_refusal_codes_without_reading_the_body() {
        use axum::{body::Body, http::Response, routing::get, Router};
        let cases: [(u16, Option<&str>, Option<&str>); 4] = [
            (
                403,
                Some("access_policy_denied"),
                Some("access_policy_denied"),
            ),
            (403, None, None),
            (403, Some("not_a_code"), None),
            (409, Some("read_only"), None),
        ];
        for (status, header, expected) in cases {
            let app = Router::new().route(
                "/api/sessions",
                get(move || async move {
                    let mut response = Response::builder().status(status);
                    if let Some(header) = header {
                        response = response.header(crate::daemon::ERROR_CODE_HEADER, header);
                    }
                    response
                        .body(Body::from_stream(futures_util::stream::pending::<
                            Result<axum::body::Bytes, std::io::Error>,
                        >()))
                        .unwrap()
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = HttpClient::new(endpoint(&base, Some("tok"))).unwrap();
            let error = tokio::time::timeout(Duration::from_secs(5), client.list_sessions(None))
                .await
                .expect("the body must not be read")
                .unwrap_err();
            server.abort();
            match (&error, expected) {
                (HttpError::Server { status: got, body }, Some(want)) => {
                    assert_eq!(got.as_u16(), status);
                    assert_eq!(body, want, "{header:?}");
                }
                (HttpError::Daemon(_), None) => {}
                _ => panic!("{header:?}: {error:?}"),
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn set_config_option_posts_the_pick_with_passphrase_credentials() {
        use super::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);

        let daemon = TestDaemon::start(PASSPHRASE).await;
        let client = HttpClient::new(daemon.endpoint.clone()).unwrap();
        client
            .set_config_option("s-1", "reasoning_effort", "high")
            .await
            .unwrap();

        let requests = daemon.config_option_requests();
        assert_eq!(requests.len(), 1);
        let (id, cookie, binding, body) = &requests[0];
        assert_eq!(id, "s-1");
        assert!(cookie
            .as_deref()
            .is_some_and(|c| c.starts_with("aoe_session=")));
        assert!(binding.is_some());
        assert_eq!(
            body,
            &serde_json::json!({"config_id": "reasoning_effort", "value": "high"})
        );
    }

    /// The three sandbox image calls against the real router, naming the watched image after the
    /// machine default moved on. A stand-in flight is the pull, so no runtime is run.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_image_status_pull_and_cancel_round_trip() {
        use crate::containers::image_pull::{self, PullState};
        use crate::server::test_support;
        const IMAGE: &str = "aoe-test/http-client-pull:latest";
        const OTHER: &str = "aoe-test/http-client-other:latest";
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| {
            c.updates.update_check_mode = crate::session::config::UpdateCheckMode::Off;
            c.sandbox.allow_image_pull = true;
            c.sandbox.default_image = Some(IMAGE.into());
        })
        .unwrap();
        let serve = |state: std::sync::Arc<crate::server::AppState>| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = test_support::build_router_for_test(state.clone());
            let shutdown = state.shutdown.clone();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
            });
            (HttpClient::new(endpoint(&base, None)).unwrap(), server)
        };

        let state = test_support::build_test_app_state(Vec::new());
        let (client, server) = serve(state.clone()).await;
        let status = client.sandbox_image_status(false, "").await.unwrap();
        assert_eq!(status.image, IMAGE);
        assert_eq!(status.pull, PullState::Idle);
        assert_eq!(status.pull_blocked, None);
        assert!(
            status.pull_command.contains(IMAGE),
            "{}",
            status.pull_command
        );

        let runtime = crate::containers::ContainerRuntime::from(
            crate::session::ContainerRuntimeName::default(),
        );
        let key = image_pull::PullKey {
            runtime: runtime.display_name(),
            image: IMAGE.into(),
        };
        // Ends by itself at the deadline, so a broken cancel fails the test instead of leaving
        // the router's waiter blocked through the runtime's shutdown.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let flight = image_pull::join_with(key, move |pull| {
            while !pull.kill.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(crate::containers::error::DockerError::Cancelled(
                "pull".into(),
            ))
        });
        let id = flight.flight_id();
        let started = client.sandbox_image_pull("").await.unwrap();
        assert_eq!(started.pull, PullState::Running(Default::default()));
        assert_eq!(
            started.flight,
            Some(id),
            "the reply names the pull it joined"
        );
        // The default moves on; a profile still uses the watched image, so it stays configured.
        crate::session::create_profile("work").unwrap();
        crate::session::update_profile_config("work", |p| {
            p.overrides.insert(
                "sandbox".into(),
                serde_json::json!({ "default_image": IMAGE }),
            );
            Ok(())
        })
        .unwrap();
        crate::session::update_config(|c| c.sandbox.default_image = Some(OTHER.into())).unwrap();
        assert_eq!(
            client.sandbox_image_status(false, "").await.unwrap().pull,
            PullState::Idle,
            "the default image isn't pulling"
        );
        let status = client.sandbox_image_status(false, IMAGE).await.unwrap();
        assert!(matches!(status.pull, PullState::Running(_)));
        assert_eq!(status.flight, Some(id));
        // A cancel naming another flight is refused, and this pull runs on.
        assert!(matches!(
            client.sandbox_image_cancel(IMAGE, Some(id + 1)).await,
            Err(HttpError::Server { status, ref body })
                if status == reqwest::StatusCode::CONFLICT && body == "pull_replaced"
        ));
        assert_eq!(
            client
                .sandbox_image_cancel(IMAGE, Some(id))
                .await
                .unwrap()
                .pull,
            PullState::Cancelled
        );
        assert!(matches!(
            client.sandbox_image_pull("aoe-test/not-configured:latest").await,
            Err(HttpError::Server { status, ref body })
                if status == reqwest::StatusCode::BAD_REQUEST && body.contains("unknown_image")
        ));
        assert!(flight
            .wait(&tokio_util::sync::CancellationToken::new())
            .is_err());
        state.shutdown.cancel();
        server.await.unwrap();

        let read_only =
            test_support::build_test_app_state_configured(Vec::new(), |s| s.read_only = true);
        let (client, server) = serve(read_only.clone()).await;
        assert_eq!(
            client
                .sandbox_image_status(false, "")
                .await
                .unwrap()
                .pull_blocked
                .as_deref(),
            Some("read_only")
        );
        assert!(matches!(
            client.sandbox_image_pull("").await,
            Err(HttpError::ReadOnly)
        ));
        read_only.shutdown.cancel();
        server.await.unwrap();
    }

    /// A newer Daemon's values in `image-status` decode to each enum's catch-all, so one new
    /// variant can't fail the whole poll.
    #[test]
    fn a_newer_daemons_image_status_values_decode() {
        use crate::containers::image_pull::{PullFailureReason, PullState};
        use crate::containers::pull_progress::{ProgressSnapshot, PullPhase};
        let status = |state: &str, pull: serde_json::Value| {
            serde_json::from_value::<SandboxImageStatus>(serde_json::json!({
                "image": "ghcr.io/example/sandbox:latest",
                "state": state,
                "dismissed": false,
                "checks_enabled": true,
                "sandbox_in_use": true,
                "pull": pull,
                "flight": null,
                "pull_blocked": null,
                "pull_command": "docker pull ghcr.io/example/sandbox:latest",
            }))
        };
        let idle = serde_json::json!({ "state": "idle" });
        for (label, state, pull, want_state, want_pull) in [
            (
                "SandboxImageAvailability",
                "stale",
                idle.clone(),
                SandboxImageAvailability::Unrecognized,
                PullState::Idle,
            ),
            (
                "PullState",
                "current",
                serde_json::json!({ "state": "verifying" }),
                SandboxImageAvailability::Current,
                PullState::Unknown,
            ),
            (
                "PullPhase",
                "current",
                serde_json::json!({ "state": "running", "phase": "verifying", "layers_done": 1, "layers_known": 2 }),
                SandboxImageAvailability::Current,
                PullState::Running(ProgressSnapshot {
                    phase: Some(PullPhase::Unknown),
                    layers_done: Some(1),
                    layers_known: Some(2),
                }),
            ),
            (
                "PullFailureReason",
                "current",
                serde_json::json!({ "state": "failed", "reason": "quota", "message": "m", "error": "e" }),
                SandboxImageAvailability::Current,
                PullState::Failed {
                    reason: PullFailureReason::Other,
                    message: "m".into(),
                    error: "e".into(),
                },
            ),
        ] {
            let status = status(state, pull)
                .unwrap_or_else(|e| panic!("{label}: a newer Daemon's value failed the poll: {e}"));
            assert_eq!(
                (status.state, status.pull),
                (want_state, want_pull),
                "{label}"
            );
        }
    }
}
