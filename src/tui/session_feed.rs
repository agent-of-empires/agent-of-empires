//! Canonical runtime subscription. Disconnects retain the last displayed state.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::TryRecvError,
        Arc,
    },
};

use crate::daemon::{
    CreateSessionBody, CreationProgress, EnsureToolBody, MutationReceipt, RuntimeEvent,
    StartSessionBody, TerminalSize, TerminalTarget,
};
use crate::daemon::{RuntimeConnection, RuntimeCursor, RuntimeSnapshot, SessionMutation};
use crate::plugin::ui_state::TerminalPage;
use crate::session::AuxiliaryTarget;

#[derive(Debug, Clone)]
pub(crate) enum SessionFeedResult {
    Snapshot(Arc<RuntimeSnapshot>),
    /// No daemon answered. The reason is for the transition log only.
    Unavailable(String),
    /// A local Daemon answered in another protocol, which reconnecting can't fix.
    Mismatched {
        attention: crate::tui::dialogs::DaemonAttention,
        summary: String,
    },
}

fn classify_connect_failure(error: &anyhow::Error) -> SessionFeedResult {
    use crate::daemon::OutdatedDaemonRemedy as Remedy;
    use crate::tui::dialogs::DaemonAttention;
    let Some(skew) = error.downcast_ref::<crate::daemon::PinnedProtocolSkew>() else {
        return SessionFeedResult::Unavailable(error.to_string());
    };
    let attention = match skew.remedy {
        None => DaemonAttention::DaemonNewer,
        Some(Remedy::Restart(daemon)) => DaemonAttention::Outdated(daemon),
        Some(Remedy::Command) => DaemonAttention::OutdatedCommand,
        Some(Remedy::External) => DaemonAttention::OutdatedManual,
    };
    SessionFeedResult::Mismatched {
        attention,
        summary: skew.summary.clone(),
    }
}

/// A reachable local Daemon on this protocol but another aoe version.
#[derive(Debug, Clone)]
pub(crate) struct VersionMismatch {
    pub attention: crate::tui::dialogs::DaemonAttention,
    /// Both versions, for the Connections row.
    pub detail: String,
}

impl VersionMismatch {
    /// What a view that needs a matching Daemon tells the user to do.
    pub(crate) fn advice(&self) -> String {
        format!("The Daemon is {}. {}", self.detail, self.attention.detail())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum VersionOrder {
    Older,
    Newer,
}

/// `None` when the versions match. An unknown or unparsable Daemon version counts as older.
fn compare_versions(daemon: Option<&str>, app: &str) -> Option<VersionOrder> {
    let parse = |version: &str| semver::Version::parse(version).ok();
    let (Some(daemon), Some(app)) = (daemon.and_then(parse), parse(app)) else {
        return Some(VersionOrder::Older);
    };
    match daemon.cmp(&app) {
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Less => Some(VersionOrder::Older),
        std::cmp::Ordering::Greater => Some(VersionOrder::Newer),
    }
}

/// `pid` is the peer-verified Daemon; without one no restart is offered.
fn version_mismatch(daemon: Option<&str>, pid: Option<u32>) -> Option<VersionMismatch> {
    use crate::daemon::OutdatedDaemonRemedy as Remedy;
    use crate::tui::dialogs::{DaemonAttention, SkewRemedy};
    let app = env!("CARGO_PKG_VERSION");
    let remedy = match compare_versions(daemon, app)? {
        VersionOrder::Newer => SkewRemedy::Newer,
        VersionOrder::Older => {
            match pid.map_or(Remedy::External, crate::cli::serve::outdated_daemon_remedy) {
                Remedy::Restart(daemon) => SkewRemedy::Restart(daemon),
                Remedy::Command => SkewRemedy::Command,
                Remedy::External => SkewRemedy::Manual,
            }
        }
    };
    let daemon = daemon.map_or("unknown version".to_owned(), |version| {
        format!("v{version}")
    });
    Some(VersionMismatch {
        attention: DaemonAttention::VersionSkew(remedy),
        detail: format!("{daemon}, AoE is v{app}"),
    })
}

/// The Daemon's version and pid from one peer-verified probe. Without a verified peer the
/// handshake version is all there is, and there is no pid.
async fn pinned_daemon(
    client: &crate::daemon::DaemonClient,
    handshake_version: Option<String>,
) -> (Option<String>, Option<u32>) {
    if client.unix_path().is_none() {
        return (handshake_version, None);
    }
    let Ok(Some(pid)) = tokio::task::spawn_blocking(crate::cli::serve::daemon_pid).await else {
        return (handshake_version, None);
    };
    match client.runtime_info_for_peer(pid).await {
        Ok(info) => (info.app_version, Some(pid)),
        Err(_) => (handshake_version, None),
    }
}

/// Where the sidebar's daemon-owned state currently comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidebarSource {
    Connecting,
    /// Disconnected; the last canonical state remains displayed.
    Disconnected,
    /// A reachable daemon publishing canonical runtime snapshots.
    Daemon,
}

const COMMAND_CAPACITY: usize = 32;

pub(crate) type Prepared = (RuntimeConnection, crate::daemon::DaemonClient);

/// Opens the runtime feed and command client on a reached Daemon. `profile` is empty in
/// all-profiles mode.
pub(crate) async fn prepare(
    endpoint: crate::daemon::DaemonEndpoint,
    profile: &str,
) -> anyhow::Result<Prepared> {
    let connection =
        RuntimeConnection::connect(&endpoint, (!profile.is_empty()).then_some(profile)).await?;
    let client = crate::acp::client::HttpClient::new(endpoint)?
        .daemon_client()
        .await?;
    Ok((connection, client))
}

pub(crate) enum SessionRequest {
    /// Leave the session's unreachable container where it is, then send the start that asked.
    LeaveContainer(Box<SessionRequest>),
    Mutation(SessionMutation),
    Trash {
        body: crate::daemon::TrashSessionBody,
        expected_epoch: String,
    },
    Purge(crate::daemon::DeleteSessionBody),
    Restore {
        leave_container: bool,
    },
    Rename(crate::daemon::RenameSessionBody),
    SetWorktreeName(crate::daemon::SetWorktreeNameBody),
    AttachProject(crate::daemon::AttachProjectBody),
    EnsureAuxiliary {
        target: AuxiliaryTarget,
        size: Option<TerminalSize>,
        adoption: Option<crate::session::LegacyToolAdoption>,
        only_if_running: bool,
    },
    EnsureAgent {
        size: Option<TerminalSize>,
        only_if_running: bool,
    },
    StartAgent {
        size: Option<TerminalSize>,
    },
    CancelCreation,
    SmartRename,
}

impl SessionRequest {
    /// This request with the user's consent to remove the session's container, for one that the
    /// Daemon may refuse without it. Drops any consent to leave one behind, which must not
    /// carry over into a deletion.
    fn removing_container(&self) -> Option<Self> {
        self.consenting(|remove, leave| {
            *remove = true;
            *leave = false;
        })
    }

    /// This request with the user's consent to leave an unreachable container where it is.
    fn leaving_container(&self) -> Option<Self> {
        let start = match self {
            Self::Restore { .. } => {
                return Some(Self::Restore {
                    leave_container: true,
                })
            }
            Self::Mutation(SessionMutation::Start(body)) => {
                Self::Mutation(SessionMutation::Start(body.clone()))
            }
            Self::Mutation(SessionMutation::Restart(body)) => {
                Self::Mutation(SessionMutation::Restart(body.clone()))
            }
            Self::EnsureAgent { size, .. } | Self::StartAgent { size } => {
                Self::StartAgent { size: *size }
            }
            Self::EnsureAuxiliary {
                target,
                size,
                adoption,
                only_if_running,
            } => Self::EnsureAuxiliary {
                target: target.clone(),
                size: *size,
                adoption: adoption.clone(),
                only_if_running: *only_if_running,
            },
            _ => return self.consenting(|_, leave| *leave = true),
        };
        Some(Self::LeaveContainer(Box::new(start)))
    }

    pub(crate) fn leaves_container(&self) -> bool {
        match self {
            Self::Rename(body) => body.leave_container,
            Self::SetWorktreeName(body) => body.leave_container,
            Self::AttachProject(body) => body.leave_container,
            Self::Restore { leave_container } => *leave_container,
            Self::LeaveContainer(_) => true,
            _ => false,
        }
    }

    fn consenting(&self, agree: impl FnOnce(&mut bool, &mut bool)) -> Option<Self> {
        match self {
            Self::Rename(body) => {
                let mut body = body.clone();
                agree(&mut body.remove_container, &mut body.leave_container);
                Some(Self::Rename(body))
            }
            Self::SetWorktreeName(body) => {
                let mut body = body.clone();
                agree(&mut body.remove_container, &mut body.leave_container);
                Some(Self::SetWorktreeName(body))
            }
            Self::AttachProject(body) => {
                let mut body = body.clone();
                agree(&mut body.remove_container, &mut body.leave_container);
                Some(Self::AttachProject(body))
            }
            _ => None,
        }
    }

    /// A click's request: it changes nothing, so however it fails there is no outcome to resolve.
    fn changes_nothing(&self) -> bool {
        matches!(
            self,
            Self::EnsureAgent {
                only_if_running: true,
                ..
            } | Self::EnsureAuxiliary {
                only_if_running: true,
                adoption: None,
                ..
            }
        )
    }
}

pub(crate) enum SessionCommandOutcome {
    Trashed(MutationReceipt<crate::daemon::TrashOutcome>),
    Purged(MutationReceipt<crate::daemon::PurgeOutcome>),
    Restored(MutationReceipt<crate::daemon::RestoreOutcome>),
    Renamed(MutationReceipt<crate::daemon::RenameOutcome>),
    WorktreeEdited(MutationReceipt<crate::daemon::WorktreeEditOutcome>),
    ProjectAttached(MutationReceipt<crate::daemon::AttachProjectOutcome>),
}

#[derive(Debug)]
enum CommandReply {
    Mutation(RuntimeCursor),
    Terminal(MutationReceipt<TerminalTarget>),
    Restart(MutationReceipt<crate::daemon::RestartOutcome>),
    Created(Box<MutationReceipt<crate::daemon::SessionResponse>>),
    Trash(MutationReceipt<crate::daemon::TrashOutcome>),
    Purge(MutationReceipt<crate::daemon::PurgeOutcome>),
    Restore(MutationReceipt<crate::daemon::RestoreOutcome>),
    Rename(MutationReceipt<crate::daemon::RenameOutcome>),
    SmartRename(MutationReceipt<()>),
    WorktreeName(MutationReceipt<crate::daemon::WorktreeEditOutcome>),
    AttachProject(MutationReceipt<crate::daemon::AttachProjectOutcome>),
    Namespace(MutationReceipt<crate::daemon::NamespaceOutcome>),
    CommittedFailure {
        cursor: RuntimeCursor,
        failure: CommandFailure,
    },
}

impl CommandReply {
    fn cursor(&self) -> &RuntimeCursor {
        match self {
            Self::Mutation(cursor) => cursor,
            Self::Terminal(receipt) => &receipt.cursor,
            Self::Restart(receipt) => &receipt.cursor,
            Self::Created(receipt) => &receipt.cursor,
            Self::Trash(receipt) => &receipt.cursor,
            Self::Purge(receipt) => &receipt.cursor,
            Self::Restore(receipt) => &receipt.cursor,
            Self::Rename(receipt) => &receipt.cursor,
            Self::SmartRename(receipt) => &receipt.cursor,
            Self::WorktreeName(receipt) => &receipt.cursor,
            Self::AttachProject(receipt) => &receipt.cursor,
            Self::Namespace(receipt) => &receipt.cursor,
            Self::CommittedFailure { cursor, .. } => cursor,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CommandFailure {
    Rejected(String),
    /// A refused creation whose `on_create` hook failed, with the daemon's text. Retrying, or
    /// creating without setup, can succeed where an ordinary refusal can't.
    CreateHookFailed(String),
    /// A refusal that the same request with `remove_container` would not get.
    ContainerRemovalRequired(String),
    /// A refusal that the same request with `leave_container` would not get.
    ContainerLeaveRequired(String),
    Unknown(String),
}

impl CommandFailure {
    /// Classify a creation before any HTTP request was submitted. Only local
    /// client construction and definitive non-timeout 4xx responses prove a
    /// refusal; every transport/server/2xx-decoding failure is indeterminate.
    fn creation(error: crate::daemon::DaemonClientError) -> Self {
        let hook_text = match &error {
            crate::daemon::DaemonClientError::Status {
                code: Some(crate::daemon::ApiErrorCode::CreateHookFailed),
                body,
                ..
            } => Some(body.clone()),
            _ => None,
        };
        match (Self::classify(error, false), hook_text) {
            // A local owner gets the daemon's own text; otherwise the summary is all there is.
            (Self::Rejected(message), Some(body)) => {
                Self::CreateHookFailed(if body.is_empty() { message } else { body })
            }
            (failure, _) => failure,
        }
    }

    /// Classify an already-submitted mutation. A definitive 4xx (except 408)
    /// is the only server response that proves it was refused. Timeouts,
    /// transport failures, 5xx, receipt mismatches, and malformed 2xx bodies
    /// all leave the outcome unknown.
    fn submitted(error: crate::daemon::DaemonClientError) -> Self {
        Self::classify(error, true)
    }

    fn classify(error: crate::daemon::DaemonClientError, submitted: bool) -> Self {
        use crate::daemon::DaemonClientError;
        let rejected = match &error {
            DaemonClientError::Status { status, code, .. } => {
                status.is_client_error()
                    && *status != reqwest::StatusCode::REQUEST_TIMEOUT
                    && *code != Some(crate::daemon::ApiErrorCode::CreateOutcomeUnknown)
            }
            DaemonClientError::PinSelection(_)
            | DaemonClientError::SetBaseRefused(_)
            | DaemonClientError::SetBaseSelectionRefused(_) => true,
            DaemonClientError::RuntimeCursorUnsupported => !submitted,
            DaemonClientError::InvalidBaseUrl { .. }
            | DaemonClientError::InvalidPathSegment
            | DaemonClientError::InvalidBearerToken
            | DaemonClientError::InvalidSessionCredential
            | DaemonClientError::InsecureCredentialTransport
            | DaemonClientError::ClientBuild => !submitted,
            DaemonClientError::Timeout
            | DaemonClientError::Transport
            | DaemonClientError::ResponseTooLarge { .. }
            | DaemonClientError::Decode(_)
            | DaemonClientError::AuthenticatedDecode
            | DaemonClientError::InvalidMutationReceipt
            | DaemonClientError::Committed { .. } => false,
            DaemonClientError::UnixTransport | DaemonClientError::PeerIdentity => false,
        };
        if matches!(
            &error,
            DaemonClientError::Status {
                code: Some(crate::daemon::ApiErrorCode::ContainerRemovalRequired),
                ..
            }
        ) {
            Self::ContainerRemovalRequired(error.to_string())
        } else if matches!(
            &error,
            DaemonClientError::Status {
                code: Some(crate::daemon::ApiErrorCode::ContainerLeaveRequired),
                ..
            }
        ) {
            Self::ContainerLeaveRequired(error.to_string())
        } else if rejected {
            Self::Rejected(error.to_string())
        } else {
            Self::Unknown(error.to_string())
        }
    }

    fn message(self) -> String {
        match self {
            Self::Rejected(message)
            | Self::CreateHookFailed(message)
            | Self::ContainerRemovalRequired(message)
            | Self::ContainerLeaveRequired(message)
            | Self::Unknown(message) => message,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NativeLease {
    grant: Arc<AtomicU64>,
    generation: u64,
    cancelled: Arc<AtomicBool>,
}

impl NativeLease {
    pub(crate) fn is_valid(&self) -> bool {
        !self.cancelled.load(Ordering::SeqCst)
            && self.grant.load(Ordering::SeqCst) == self.generation
    }

    pub(crate) fn cancel_continuation(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// True once the native grant this lease was issued under has changed.
    pub(crate) fn revoked(&self) -> bool {
        self.grant.load(Ordering::SeqCst) != self.generation
    }

    #[cfg(test)]
    pub(crate) fn valid_for_test() -> Self {
        Self {
            grant: Arc::new(AtomicU64::new(1)),
            generation: 1,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NativeInputLease {
    grant: Arc<AtomicU64>,
    generation: u64,
}

impl NativeInputLease {
    pub(crate) fn is_valid(&self) -> bool {
        self.grant.load(Ordering::SeqCst) == self.generation
    }

    pub(crate) fn same_authority(&self, other: &Self) -> bool {
        self.generation == other.generation && Arc::ptr_eq(&self.grant, &other.grant)
    }

    pub(crate) fn with_valid_effect<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.is_valid() {
            return None;
        }
        let result = effect();
        self.is_valid().then_some(result)
    }

    #[cfg(test)]
    pub(crate) fn valid_for_test() -> Self {
        Self {
            grant: Arc::new(AtomicU64::new(1)),
            generation: 1,
        }
    }

    #[cfg(test)]
    pub(crate) fn revoke_for_test(&self) {
        set_grant(&self.grant, false);
    }
}

pub(crate) struct NativePreparation {
    pub lease: NativeLease,
    pub result: tokio::sync::oneshot::Receiver<Result<PreparedTerminal, String>>,
}

pub(crate) struct PreparedTerminal {
    pub tmux_name: String,
    pub recovery: Option<RecoveryPane>,
    pub input_pane: Option<crate::session::LegacyToolObservation>,
}

pub(crate) struct RecoveryPane {
    pub generation: u64,
    pub identity: crate::daemon::AgentPaneIdentity,
}

enum CommandRequest {
    Session { id: String, request: SessionRequest },
    Create(Box<CreateSessionBody>),
    Namespace(crate::daemon::NamespaceMutation),
    SidebarView(crate::daemon::SidebarViewPatch),
    WorkspaceOrdering(crate::daemon::WorkspaceOrderingPatch),
}

/// A pick queued behind the write in flight, bound to the lease it was admitted under.
struct QueuedSidebarView {
    patch: crate::daemon::SidebarViewPatch,
    grant: Arc<AtomicU64>,
    lease: u64,
}

enum PendingWrite {
    Sent(tokio::sync::oneshot::Receiver<Result<CommandReply, CommandFailure>>),
    Committed(RuntimeCursor),
}

/// Why a shared-order or sidebar-view write did not settle.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ViewWriteFailure {
    /// The Daemon refused it.
    Refused(String),
    /// The reply was lost, so it may have committed.
    Unconfirmed(String),
}

impl std::fmt::Display for ViewWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(message) | Self::Unconfirmed(message) => f.write_str(message),
        }
    }
}

/// How a shared-order or sidebar-view write the Daemon accepted settled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ViewWriteSettled {
    /// A snapshot at or after this receipt is applied.
    Applied(RuntimeCursor),
    /// A replacement Daemon's snapshot arrived first, so the receipt is unconfirmed.
    Superseded,
}

struct SessionCommand {
    request: CommandRequest,
    lease: u64,
    native: Option<NativeLease>,
    result: tokio::sync::oneshot::Sender<Result<CommandReply, CommandFailure>>,
}

#[cfg(test)]
pub(crate) struct CapturedRequest {
    pub id: String,
    pub request: SessionRequest,
    reply: tokio::sync::oneshot::Sender<Result<CommandReply, CommandFailure>>,
}
#[cfg(test)]
impl CapturedRequest {
    pub fn refuse_for_container(self, message: &str) {
        let reply = Err(CommandFailure::ContainerRemovalRequired(message.into()));
        assert!(self.reply.send(reply).is_ok());
    }

    pub fn finish(self, result: Result<SessionCommandOutcome, String>) {
        let reply = result
            .map(|outcome| match outcome {
                SessionCommandOutcome::Trashed(receipt) => CommandReply::Trash(receipt),
                SessionCommandOutcome::Purged(receipt) => CommandReply::Purge(receipt),
                SessionCommandOutcome::Restored(receipt) => CommandReply::Restore(receipt),
                SessionCommandOutcome::Renamed(receipt) => CommandReply::Rename(receipt),
                SessionCommandOutcome::WorktreeEdited(receipt) => {
                    CommandReply::WorktreeName(receipt)
                }
                SessionCommandOutcome::ProjectAttached(receipt) => {
                    CommandReply::AttachProject(receipt)
                }
            })
            .map_err(CommandFailure::Rejected);
        assert!(self.reply.send(reply).is_ok());
    }

    /// Answer with the pane the Daemon confirmed.
    pub fn prepared(self, cursor: RuntimeCursor, outcome: TerminalTarget) {
        let reply = CommandReply::Terminal(MutationReceipt { cursor, outcome });
        assert!(self.reply.send(Ok(reply)).is_ok());
    }

    /// Answer with a committed change, and with `refused` that what followed it was refused.
    pub fn commit(self, cursor: RuntimeCursor, refused: bool) {
        let reply = if refused {
            let failure = CommandFailure::Rejected("refused".into());
            CommandReply::CommittedFailure { cursor, failure }
        } else {
            CommandReply::Mutation(cursor)
        };
        assert!(self.reply.send(Ok(reply)).is_ok());
    }
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) enum ViewWrite {
    Ordering(crate::daemon::WorkspaceOrderingPatch),
    SidebarView(crate::daemon::SidebarViewPatch),
}
#[cfg(test)]
pub(crate) struct HeldReply(tokio::sync::oneshot::Sender<Result<CommandReply, CommandFailure>>);
#[cfg(test)]
impl HeldReply {
    /// Ends the request as if its reply were lost.
    pub fn lose(self) {
        drop(self.0);
    }
}
#[cfg(test)]
pub(crate) struct CapturedViewWrite {
    pub write: ViewWrite,
    reply: tokio::sync::oneshot::Sender<Result<CommandReply, CommandFailure>>,
}
#[cfg(test)]
impl CapturedViewWrite {
    pub fn finish(self, result: Result<RuntimeCursor, String>) -> ViewWrite {
        let reply = result
            .map(CommandReply::Mutation)
            .map_err(CommandFailure::Rejected);
        assert!(self.reply.send(reply).is_ok());
        self.write
    }

    /// Ends the write as if its reply were lost after the Daemon admitted it.
    pub fn finish_unconfirmed(self, message: &str) {
        let reply = Err(CommandFailure::Unknown(message.into()));
        assert!(self.reply.send(reply).is_ok());
    }
}

struct PendingNamespace {
    grant: Arc<AtomicU64>,
    lease: u64,
    result: tokio::sync::oneshot::Receiver<Result<CommandReply, CommandFailure>>,
    reply: Option<MutationReceipt<crate::daemon::NamespaceOutcome>>,
}

struct PendingTerminal {
    /// `None` means the session's own agent pane, which the snapshot reports
    /// through `agent_pane` rather than the auxiliary list.
    target: Option<AuxiliaryTarget>,
    agent_origin: Option<AgentPreparationOrigin>,
    cancelled: Arc<AtomicBool>,
    result: tokio::sync::oneshot::Sender<Result<PreparedTerminal, String>>,
}

struct AgentPreparationOrigin {
    generation: u64,
    live_error: bool,
}

struct DeferredNativePreparation {
    request: SessionRequest,
    native: NativeLease,
    terminal: PendingTerminal,
    epoch: String,
    profile: String,
    lifecycle_generation: u64,
    created_at: String,
}

impl DeferredNativePreparation {
    fn matches(&self, id: &str, snapshot: &RuntimeSnapshot) -> bool {
        snapshot.cursor.epoch == self.epoch
            && snapshot.contents.sessions.iter().any(|row| {
                row.id == id
                    && row.profile == self.profile
                    && row.lifecycle_generation == self.lifecycle_generation
                    && row.created_at == self.created_at
            })
    }

    fn reject(self, message: &str) {
        let _ = self.terminal.result.send(Err(message.into()));
    }
}

struct PendingCommand {
    grant: Arc<AtomicU64>,
    lease: u64,
    result: tokio::sync::oneshot::Receiver<Result<CommandReply, CommandFailure>>,
    reply: Option<CommandReply>,
    terminal: Option<PendingTerminal>,
    marks_unread: bool,
    is_engagement: bool,
    changes_nothing: bool,
    consents: (Option<SessionRequest>, Option<SessionRequest>),
    deferred_native: Option<Box<DeferredNativePreparation>>,
    diff_save: Option<tokio::sync::oneshot::Sender<Result<RuntimeCursor, CommandFailure>>>,
}

impl PendingCommand {
    /// Whether the person moved on from the pane this command prepares.
    fn superseded(&self) -> bool {
        self.terminal
            .as_ref()
            .is_some_and(|terminal| terminal.cancelled.load(Ordering::SeqCst))
    }

    /// The failure of a command whose answer was lost.
    fn interrupted(&self, message: &str) -> CommandFailure {
        if self.changes_nothing {
            CommandFailure::Rejected(message.into())
        } else {
            CommandFailure::Unknown(format!("{message}; outcome unknown"))
        }
    }

    /// Whether `failure` leaves a change someone asked for in doubt. A lost "last used" or read stamp
    /// does not: the next snapshot shows the row as it is.
    fn in_doubt(&self, failure: &CommandFailure) -> bool {
        matches!(failure, CommandFailure::Unknown(_)) && !self.is_engagement
    }

    /// The pane request waiting behind a superseded one, if `failure` is a known refusal: that is
    /// about the pane left behind, not the next one.
    fn successor(&mut self, failure: &CommandFailure) -> Option<Box<DeferredNativePreparation>> {
        (self.superseded() && !matches!(failure, CommandFailure::Unknown(_)))
            .then(|| self.deferred_native.take())
            .flatten()
    }

    fn fail(&mut self, id: &str, failure: CommandFailure, errors: &mut Vec<SessionCommandError>) {
        let unknown = matches!(&failure, CommandFailure::Unknown(_));
        let (removing, leaving) = std::mem::take(&mut self.consents);
        let removing_container = match &failure {
            CommandFailure::ContainerRemovalRequired(_) => removing,
            CommandFailure::ContainerLeaveRequired(_) => leaving,
            _ => None,
        };
        let diff_failure = self.diff_save.take();
        if let Some(result) = diff_failure {
            let _ = result.send(Err(failure.clone()));
        }
        let message = failure.message();
        if let Some(deferred) = self.deferred_native.take() {
            deferred.reject(&message);
        }
        if let Some(terminal) = self.terminal.take() {
            let _ = terminal.result.send(Err(message.clone()));
            if !unknown && removing_container.is_none() {
                return;
            }
            // An unknown outcome blocks the row until it is resolved, and the
            // queued error is the only path to that prompt. A native command
            // carrying a terminal must queue it too, or the row stays blocked
            // with nothing to unblock it.
        }
        if unknown && self.is_engagement {
            return;
        }
        errors.push(SessionCommandError {
            id: id.into(),
            message,
            marks_unread: self.marks_unread,
            outcome_unknown: unknown,
            removing_container,
        });
    }
}

pub(crate) struct SessionCommandError {
    pub id: String,
    pub message: String,
    pub marks_unread: bool,
    pub(crate) outcome_unknown: bool,
    /// The request to send once the user agrees to remove the session's container.
    pub(crate) removing_container: Option<SessionRequest>,
}

/// One in-flight daemon creation, correlated with the caller's own row by
/// `token` because the session id does not exist until the daemon commits.
struct PendingCreation {
    grant: Arc<AtomicU64>,
    lease: u64,
    result: tokio::sync::oneshot::Receiver<Result<CommandReply, CommandFailure>>,
    receipt: Option<Box<MutationReceipt<crate::daemon::SessionResponse>>>,
}

/// Statuses that permit attachment without a separate confirmation that the pane survived.
fn status_allows_attachment(status: &str) -> bool {
    matches!(
        status,
        "Running" | "Waiting" | "Idle" | "Starting" | "Unknown"
    )
}

/// Why the daemon refuses mutations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MutationBlock {
    ReadOnly,
    Offline,
}

fn set_grant(grant: &AtomicU64, allowed: bool) {
    // Renamed to try_update in the standard library; the MSRV this builds against
    // does not have it yet. Upstream carries the same allowance.
    #[allow(deprecated)]
    let _ = grant.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
        ((value & 1 == 1) != allowed).then(|| value + 1)
    });
}

async fn run_namespace(
    client: &crate::daemon::DaemonClient,
    request: crate::daemon::NamespaceMutation,
    epoch: &str,
) -> Result<MutationReceipt<crate::daemon::NamespaceOutcome>, crate::daemon::DaemonClientError> {
    use crate::daemon::{NamespaceMutation as N, NamespaceOutcome as O};
    match request {
        N::CreateGroup(body) => {
            client
                .create_group(&body, epoch)
                .await
                .map(|cursor| MutationReceipt {
                    cursor,
                    outcome: O::Committed,
                })
        }
        N::CollapseGroup(body) => {
            client
                .collapse_group(&body, epoch)
                .await
                .map(|cursor| MutationReceipt {
                    cursor,
                    outcome: O::Committed,
                })
        }
        N::HideGroup(body) => client
            .hide_group(&body, epoch)
            .await
            .map(|cursor| MutationReceipt {
                cursor,
                outcome: O::Committed,
            }),
        N::MoveGroup(body) => client
            .move_group(&body, epoch)
            .await
            .map(|cursor| MutationReceipt {
                cursor,
                outcome: O::Committed,
            }),
        N::DeleteGroup(body) => client
            .delete_group(&body, epoch)
            .await
            .map(|r| MutationReceipt {
                cursor: r.cursor,
                outcome: O::DeletedGroup(r.outcome),
            }),
        N::Reorder(body) => client.reorder(&body, epoch).await.map(|r| MutationReceipt {
            cursor: r.cursor,
            outcome: O::Reordered(r.outcome),
        }),
        N::Profile(body) => {
            client
                .mutate_profile(&body, epoch)
                .await
                .map(|cursor| MutationReceipt {
                    cursor,
                    outcome: O::Committed,
                })
        }
    }
}

async fn run_command_writer(
    client: crate::daemon::DaemonClient,
    epoch: String,
    grant: Arc<AtomicU64>,
    mut requests: tokio::sync::mpsc::Receiver<SessionCommand>,
    #[cfg(test)] creation_count: Option<tokio::sync::watch::Sender<usize>>,
) {
    let mut creations = tokio::task::JoinSet::new();
    let mut preparations = tokio::task::JoinSet::new();
    loop {
        let request = tokio::select! {
            request = requests.recv() => match request {
                Some(request) => request,
                None => break,
            },
            _ = creations.join_next(), if !creations.is_empty() => {
                #[cfg(test)]
                if let Some(count) = &creation_count {
                    count.send_replace(creations.len());
                }
                continue;
            }
            _ = preparations.join_next(), if !preparations.is_empty() => continue,
        };
        if matches!(&request.request, CommandRequest::Create(_))
            && request.native.as_ref().map_or_else(
                || grant.load(Ordering::SeqCst) == request.lease,
                NativeLease::is_valid,
            )
        {
            let SessionCommand {
                request: CommandRequest::Create(body),
                result,
                ..
            } = request
            else {
                unreachable!()
            };
            let client = client.clone();
            let epoch = epoch.clone();
            creations.spawn(async move {
                let outcome = client
                    .create_session(&body, &epoch, crate::daemon::PromptOrigin::Tui)
                    .await
                    .map(|receipt| CommandReply::Created(Box::new(receipt)))
                    .map_err(CommandFailure::creation);
                let _ = result.send(outcome);
            });
            #[cfg(test)]
            if let Some(count) = &creation_count {
                count.send_replace(creations.len());
            }
            continue;
        }
        let is_preparation = matches!(
            &request.request,
            CommandRequest::Session {
                request: SessionRequest::EnsureAgent { .. }
                    | SessionRequest::StartAgent { .. }
                    | SessionRequest::EnsureAuxiliary { .. }
                    | SessionRequest::AttachProject(_)
                    | SessionRequest::LeaveContainer(_)
                    | SessionRequest::Mutation(
                        SessionMutation::Start(_) | SessionMutation::Restart(_)
                    ),
                ..
            }
        );
        if is_preparation {
            let client = client.clone();
            let epoch = epoch.clone();
            let grant = grant.clone();
            preparations.spawn(crate::task_util::supervise(
                "tui.session_preparation",
                crate::task_util::PanicPolicy::Log,
                async move {
                    run_queued_command(&client, &epoch, &grant, request).await;
                },
            ));
        } else {
            run_queued_command(&client, &epoch, &grant, request).await;
        }
    }
    creations.shutdown().await;
    preparations.shutdown().await;
}

async fn run_queued_command(
    client: &crate::daemon::DaemonClient,
    epoch: &str,
    grant: &AtomicU64,
    request: SessionCommand,
) {
    let allowed = request.native.as_ref().map_or_else(
        || grant.load(Ordering::SeqCst) == request.lease,
        NativeLease::is_valid,
    );
    let changes_nothing = matches!(
        &request.request,
        CommandRequest::Session { request, .. } if request.changes_nothing()
    );
    let mut left = Ok(());
    let request = match request {
        SessionCommand {
            request:
                CommandRequest::Session {
                    id,
                    request: SessionRequest::LeaveContainer(start),
                },
            native,
            lease,
            result,
        } => {
            if allowed {
                left = client.leave_container(&id).await.map(|_| ());
            }
            SessionCommand {
                request: CommandRequest::Session {
                    id,
                    request: *start,
                },
                native,
                lease,
                result,
            }
        }
        request => request,
    };
    let result = if let Err(error) = left {
        Err(CommandFailure::submitted(error))
    } else if !allowed {
        Err(CommandFailure::Rejected(
            "Request not submitted: runtime permission changed or continuation was cancelled"
                .into(),
        ))
    } else {
        match request.request {
            CommandRequest::Create(_) => unreachable!(),
            CommandRequest::Namespace(mutation) => run_namespace(client, mutation, epoch)
                .await
                .map(CommandReply::Namespace),
            CommandRequest::SidebarView(patch) => client
                .set_sidebar_view(&patch, epoch)
                .await
                .map(CommandReply::Mutation),
            CommandRequest::WorkspaceOrdering(patch) => client
                .set_workspace_ordering(&patch, epoch)
                .await
                .map(CommandReply::Mutation),
            CommandRequest::Session { id, request } => match request {
                SessionRequest::LeaveContainer(_) => unreachable!("sent above"),
                SessionRequest::SmartRename => {
                    client
                        .smart_rename_session(&id, epoch)
                        .await
                        .map(|receipt| {
                            CommandReply::SmartRename(MutationReceipt {
                                cursor: receipt.cursor,
                                outcome: (),
                            })
                        })
                }
                SessionRequest::Trash {
                    body,
                    expected_epoch,
                } => client
                    .trash_session(&id, &body, &expected_epoch)
                    .await
                    .map(CommandReply::Trash),
                SessionRequest::Purge(body) => client
                    .purge_session(&id, &body, epoch)
                    .await
                    .map(CommandReply::Purge),
                SessionRequest::Restore { leave_container } => client
                    .restore_session(
                        &id,
                        &crate::daemon::RestoreSessionBody { leave_container },
                        epoch,
                    )
                    .await
                    .map(CommandReply::Restore),
                SessionRequest::Rename(body) => client
                    .rename_session(&id, &body, epoch)
                    .await
                    .map(CommandReply::Rename),
                SessionRequest::SetWorktreeName(body) => client
                    .set_worktree_name(&id, &body, epoch)
                    .await
                    .map(CommandReply::WorktreeName),
                SessionRequest::AttachProject(body) => client
                    .attach_session_project(&id, &body, epoch)
                    .await
                    .map(CommandReply::AttachProject),
                SessionRequest::Mutation(SessionMutation::Restart(body)) => client
                    .restart_session(&id, &body, epoch)
                    .await
                    .map(CommandReply::Restart),
                SessionRequest::Mutation(mutation) => client
                    .mutate_session(&id, &mutation, epoch)
                    .await
                    .map(CommandReply::Mutation),
                SessionRequest::EnsureAuxiliary {
                    target,
                    size,
                    adoption,
                    only_if_running,
                } => {
                    let body = StartSessionBody {
                        size,
                        only_if_running,
                    };
                    let receipt = match target {
                        AuxiliaryTarget::Host { index } => {
                            client.ensure_terminal(&id, index, &body, epoch).await
                        }
                        AuxiliaryTarget::Container { index } => {
                            client
                                .ensure_container_terminal(&id, index, &body, epoch)
                                .await
                        }
                        AuxiliaryTarget::Tool { tool_name } => {
                            client
                                .ensure_tool(
                                    &id,
                                    &EnsureToolBody {
                                        tool_name,
                                        size,
                                        adoption,
                                        only_if_running,
                                    },
                                    epoch,
                                )
                                .await
                        }
                    };
                    receipt.map(CommandReply::Terminal)
                }
                SessionRequest::EnsureAgent {
                    size,
                    only_if_running,
                } => client
                    .ensure_agent(
                        &id,
                        &StartSessionBody {
                            size,
                            only_if_running,
                        },
                        epoch,
                    )
                    .await
                    .map(CommandReply::Terminal),
                SessionRequest::StartAgent { size } => match client
                    .mutate_session(
                        &id,
                        &SessionMutation::Start(StartSessionBody {
                            size,
                            ..Default::default()
                        }),
                        epoch,
                    )
                    .await
                {
                    Ok(cursor) => match client
                        .ensure_agent(&id, &StartSessionBody::default(), epoch)
                        .await
                    {
                        Ok(mut receipt) => {
                            receipt.cursor.revision = receipt.cursor.revision.max(cursor.revision);
                            Ok(CommandReply::Terminal(receipt))
                        }
                        Err(error) => {
                            let mut cursor = cursor;
                            if let crate::daemon::DaemonClientError::Committed {
                                cursor: committed,
                                ..
                            } = &error
                            {
                                cursor.revision = cursor.revision.max(committed.revision);
                            }
                            let mut failure = match error {
                                error @ crate::daemon::DaemonClientError::Committed {
                                    code:
                                        crate::daemon::ApiErrorCode::ManagedResumeRefused(_)
                                        | crate::daemon::ApiErrorCode::SandboxMigrationDeferred
                                        | crate::daemon::ApiErrorCode::LaunchIndeterminate
                                        | crate::daemon::ApiErrorCode::SandboxMigrationFailed,
                                    ..
                                } => CommandFailure::Rejected(error.to_string()),
                                error => CommandFailure::submitted(error),
                            };
                            match &mut failure {
                                CommandFailure::Rejected(message)
                                | CommandFailure::CreateHookFailed(message)
                                | CommandFailure::ContainerRemovalRequired(message)
                                | CommandFailure::ContainerLeaveRequired(message)
                                | CommandFailure::Unknown(message) => {
                                    message.insert_str(
                                        0,
                                        "Session started; pane preparation failed: ",
                                    );
                                }
                            }
                            Ok(CommandReply::CommittedFailure { cursor, failure })
                        }
                    },
                    Err(error) => Err(error),
                },
                SessionRequest::CancelCreation => client
                    .cancel_creation(&id, epoch)
                    .await
                    .map(CommandReply::Mutation),
            },
        }
        .or_else(|error| match error {
            error if changes_nothing => Err(CommandFailure::Rejected(error.to_string())),
            error @ crate::daemon::DaemonClientError::Committed { .. } => {
                let message = error.to_string();
                let crate::daemon::DaemonClientError::Committed { cursor, code, .. } = error else {
                    unreachable!();
                };
                let failure = if matches!(
                    code,
                    crate::daemon::ApiErrorCode::PurgeFailed
                        | crate::daemon::ApiErrorCode::ManagedResumeRefused(_)
                        | crate::daemon::ApiErrorCode::SandboxMigrationDeferred
                        | crate::daemon::ApiErrorCode::LaunchIndeterminate
                        | crate::daemon::ApiErrorCode::SandboxMigrationFailed
                ) {
                    CommandFailure::Rejected(message)
                } else {
                    CommandFailure::Unknown(message)
                };
                Ok(CommandReply::CommittedFailure { cursor, failure })
            }
            error => Err(CommandFailure::submitted(error)),
        })
    };
    let _ = request.result.send(result);
}

#[derive(Clone)]
struct QuitCancellationHandle {
    client: crate::daemon::DaemonClient,
    epoch: String,
    grant: Arc<AtomicU64>,
}

pub struct SessionFeed {
    sender: tokio::sync::watch::Sender<Option<SessionFeedResult>>,
    receiver: tokio::sync::watch::Receiver<Option<SessionFeedResult>>,
    /// Advisory creation progress, on its own channel so a busy hook cannot
    /// overwrite an unapplied canonical snapshot.
    progress: tokio::sync::watch::Sender<Option<Vec<CreationProgress>>>,
    progress_receiver: tokio::sync::watch::Receiver<Option<Vec<CreationProgress>>>,
    diagnostics: tokio::sync::watch::Sender<Vec<crate::daemon::OwnerLoadDiagnostic>>,
    diagnostics_receiver: tokio::sync::watch::Receiver<Vec<crate::daemon::OwnerLoadDiagnostic>>,
    sandbox_progress: tokio::sync::watch::Sender<Vec<crate::daemon::SandboxProgress>>,
    sandbox_progress_receiver: tokio::sync::watch::Receiver<Vec<crate::daemon::SandboxProgress>>,
    quit_control: tokio::sync::watch::Sender<Option<QuitCancellationHandle>>,
    task: Option<tokio::task::JoinHandle<()>>,
    grant: Arc<AtomicU64>,
    native_grant: Arc<AtomicU64>,
    /// CityHall client mode is a handshake property rather than a per-revision
    /// grant, so it is recorded once per connection and read by the local-write
    /// gate on the home view.
    cityhall: Arc<AtomicBool>,
    /// Whether the attached Daemon serves read-only, also a handshake property.
    read_only: Arc<AtomicBool>,
    version_mismatch: Arc<std::sync::Mutex<Option<VersionMismatch>>>,
    commands: Option<tokio::sync::mpsc::Sender<SessionCommand>>,
    pending: HashMap<String, PendingCommand>,
    pending_creations: HashMap<String, PendingCreation>,
    pending_namespace: Option<PendingNamespace>,
    pending_sidebar_view: Option<PendingWrite>,
    /// Picks made while a sidebar view write is in flight, sent once it settles so its
    /// outcome is still reported.
    queued_sidebar_view: Option<QueuedSidebarView>,
    pending_ordering: Option<PendingWrite>,
    namespace_quarantined: bool,
    row_outcomes: Vec<(String, SessionCommandOutcome)>,
    bulk_queue: VecDeque<(String, SessionRequest)>,
    bulk_errors: Vec<SessionCommandError>,
    applied: Option<Arc<RuntimeSnapshot>>,
    /// Sessions whose last submitted mutation had an unknown outcome. A
    /// reconnect alone cannot prove the old request was or was not applied, so
    /// the fence survives reconnect and is deliberately operator-resolved.
    quarantined: HashSet<String>,
}

impl SessionFeed {
    pub fn new() -> Self {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        let (progress, progress_receiver) = tokio::sync::watch::channel(None);
        let (quit_control, _) = tokio::sync::watch::channel(None);
        let (diagnostics, diagnostics_receiver) = tokio::sync::watch::channel(Vec::new());
        let (sandbox_progress, sandbox_progress_receiver) = tokio::sync::watch::channel(Vec::new());
        Self {
            sender,
            receiver,
            progress,
            progress_receiver,
            quit_control,
            task: None,
            diagnostics,
            diagnostics_receiver,
            sandbox_progress,
            sandbox_progress_receiver,
            grant: Arc::new(AtomicU64::new(0)),
            native_grant: Arc::new(AtomicU64::new(0)),
            cityhall: Arc::new(AtomicBool::new(false)),
            read_only: Arc::new(AtomicBool::new(false)),
            version_mismatch: Arc::default(),
            commands: None,
            pending: HashMap::new(),
            pending_creations: HashMap::new(),
            pending_namespace: None,
            pending_sidebar_view: None,
            queued_sidebar_view: None,
            pending_ordering: None,
            namespace_quarantined: false,
            row_outcomes: Vec::new(),
            applied: None,
            bulk_errors: Vec::new(),
            quarantined: HashSet::new(),
            bulk_queue: VecDeque::new(),
        }
    }

    pub(crate) fn suspend_for_dashboard(&mut self) {
        set_grant(&self.grant, false);
        set_grant(&self.native_grant, false);
        self.quit_control.send_replace(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.commands = None;
        (self.sender, self.receiver) = tokio::sync::watch::channel(None);
    }

    pub(crate) fn connect_prepared(&mut self, profile: String, prepared: Option<Prepared>) {
        set_grant(&self.grant, false);
        set_grant(&self.native_grant, false);
        self.quit_control.send_replace(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let (sender, receiver) = tokio::sync::watch::channel(None);
        self.sender = sender;
        self.receiver = receiver;
        self.applied = None;
        let grant = Arc::new(AtomicU64::new(0));
        self.grant = grant.clone();
        let native_grant = Arc::new(AtomicU64::new(0));
        self.native_grant = native_grant.clone();
        let cityhall = Arc::new(AtomicBool::new(false));
        self.cityhall = cityhall.clone();
        let read_only = Arc::new(AtomicBool::new(false));
        self.read_only = read_only.clone();
        let mismatch_cell = Arc::new(std::sync::Mutex::new(None));
        self.version_mismatch = mismatch_cell.clone();
        let (commands, requests) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(commands);
        let (progress, progress_receiver) = tokio::sync::watch::channel(None);
        self.progress = progress.clone();
        self.progress_receiver = progress_receiver;
        let sender = self.sender.clone();
        let quit_control = self.quit_control.clone();
        let diagnostics = self.diagnostics.clone();
        let sandbox_progress = self.sandbox_progress.clone();
        sandbox_progress.send_replace(Vec::new());
        self.task = Some(tokio::spawn(async move {
            let result: anyhow::Result<()> = async {
                let (mut connection, client) = match prepared {
                    Some(prepared) => prepared,
                    None => {
                        let endpoint =
                            crate::cli::daemon_start::ensure_native_daemon(&profile).await?;
                        prepare(endpoint, &profile).await?
                    }
                };
                let epoch = connection.info().epoch.clone();
                diagnostics.send_replace(connection.info().owner_diagnostics.clone());
                cityhall.store(connection.info().cityhall_mode, Ordering::SeqCst);
                read_only.store(connection.info().read_only, Ordering::SeqCst);
                let (app_version, pid) =
                    pinned_daemon(&client, connection.info().app_version.clone()).await;
                let mismatch = tokio::task::spawn_blocking(move || {
                    version_mismatch(app_version.as_deref(), pid)
                })
                .await?;
                *mismatch_cell.lock().unwrap() = mismatch;
                set_grant(&grant, connection.mutations_allowed());
                set_grant(&native_grant, connection.native_interaction_allowed());
                quit_control.send_replace(Some(QuitCancellationHandle {
                    client: client.clone(),
                    epoch: epoch.clone(),
                    grant: grant.clone(),
                }));
                sender.send_replace(Some(SessionFeedResult::Snapshot(
                    connection.snapshot().clone(),
                )));
                progress.send_replace(Some(connection.creation_progress().to_vec()));
                let read = async {
                    loop {
                        match connection.next_event().await {
                            Ok(RuntimeEvent::Snapshot(snapshot)) => {
                                set_grant(&grant, connection.mutations_allowed());
                                set_grant(&native_grant, connection.native_interaction_allowed());
                                sender.send_replace(Some(SessionFeedResult::Snapshot(snapshot)));
                            }
                            Ok(RuntimeEvent::OwnerDiagnostics(current)) => {
                                diagnostics.send_replace(current);
                            }
                            Ok(RuntimeEvent::Progress(progresses)) => {
                                progress.send_replace(Some(progresses));
                            }
                            Ok(RuntimeEvent::Sandbox(current)) => {
                                sandbox_progress.send_replace(current);
                            }
                            Err(error) => {
                                set_grant(&grant, false);
                                set_grant(&native_grant, false);
                                progress.send_replace(Some(Vec::new()));
                                sandbox_progress.send_replace(Vec::new());
                                sender.send_replace(Some(SessionFeedResult::Unavailable(
                                    error.to_string(),
                                )));
                                break;
                            }
                        }
                    }
                };
                let write = run_command_writer(
                    client,
                    epoch,
                    grant.clone(),
                    requests,
                    #[cfg(test)]
                    None,
                );
                tokio::join!(read, write);
                Ok(())
            }
            .await;
            set_grant(&grant, false);
            set_grant(&native_grant, false);
            quit_control.send_replace(None);
            sandbox_progress.send_replace(Vec::new());
            if let Err(error) = result {
                sender.send_replace(Some(classify_connect_failure(&error)));
            }
        }));
    }
    pub(crate) fn poll_sandbox_progress(&mut self) -> bool {
        let changed = self
            .sandbox_progress_receiver
            .has_changed()
            .unwrap_or(false);
        self.sandbox_progress_receiver.borrow_and_update();
        changed
    }

    pub(crate) fn sandbox_status_line(&self) -> Option<String> {
        if !self.native_interaction_available() {
            return None;
        }
        let progress = self.sandbox_progress_receiver.borrow();
        let current = progress.iter().find(|item| {
            self.pending.contains_key(&item.session_id)
                && self
                    .applied_session(&item.session_id)
                    .is_some_and(|row| row.profile == item.profile)
        })?;
        let title = &self.applied_session(&current.session_id)?.title;
        Some(format!(
            "moving the agent store of '{title}': {}",
            current.activity
        ))
    }

    pub(crate) fn take_diagnostics(&mut self) -> Option<Vec<crate::daemon::OwnerLoadDiagnostic>> {
        self.diagnostics_receiver
            .has_changed()
            .unwrap_or(false)
            .then(|| self.diagnostics_receiver.borrow_and_update().clone())
    }

    pub(crate) fn latest_snapshot(&self) -> Option<Arc<RuntimeSnapshot>> {
        match self.receiver.borrow().as_ref() {
            Some(SessionFeedResult::Snapshot(snapshot)) => Some(snapshot.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn native_lease_for_test(&self) -> NativeLease {
        NativeLease {
            grant: self.native_grant.clone(),
            generation: self.native_grant.load(Ordering::SeqCst),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Why mutations are unavailable; `None` when they are available.
    pub(crate) fn mutation_block(&self) -> Option<MutationBlock> {
        if self.mutations_available() {
            return None;
        }
        // The writer keeps its channel open after the read side drops, so the
        // latest runtime result decides whether the daemon is still there.
        let connected = matches!(
            self.receiver.borrow().as_ref(),
            Some(SessionFeedResult::Snapshot(_))
        ) && self
            .commands
            .as_ref()
            .is_some_and(|commands| !commands.is_closed());
        Some(if connected {
            MutationBlock::ReadOnly
        } else {
            MutationBlock::Offline
        })
    }

    pub(crate) fn mutations_available(&self) -> bool {
        self.grant.load(Ordering::SeqCst) & 1 == 1
            && self
                .commands
                .as_ref()
                .is_some_and(|commands| !commands.is_closed())
    }

    /// True when the attached runtime serves a CityHall client, which enforces
    /// a narrower mutation policy than the local owner this process runs as.
    pub(crate) fn cityhall_mode(&self) -> bool {
        self.cityhall.load(Ordering::SeqCst)
    }

    /// True when the attached Daemon was started read-only.
    pub(crate) fn daemon_read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    pub(crate) fn version_mismatch(&self) -> Option<VersionMismatch> {
        self.version_mismatch.lock().unwrap().clone()
    }

    pub(crate) fn native_interaction_available(&self) -> bool {
        self.native_grant.load(Ordering::SeqCst) & 1 == 1
            && self
                .commands
                .as_ref()
                .is_some_and(|commands| !commands.is_closed())
    }

    pub(crate) fn native_input_lease(&self) -> Option<NativeInputLease> {
        let generation = self.native_grant.load(Ordering::SeqCst);
        if generation & 1 == 0 || !self.native_interaction_available() {
            return None;
        }
        Some(NativeInputLease {
            grant: self.native_grant.clone(),
            generation,
        })
    }

    pub(crate) fn can_submit(&self, id: &str) -> bool {
        self.mutations_available()
            && !self.namespace_blocked()
            && !self.quarantined.contains(id)
            && !self.pending.contains_key(id)
            && self.pending.len() < COMMAND_CAPACITY
            && !self.bulk_queue.iter().any(|(queued, _)| queued == id)
    }

    /// Operator-confirmed resolution of an unknown mutation outcome. The
    /// current applied canonical snapshot proves the view is synchronized, but
    /// deliberately does not infer the lost mutation's result.
    pub(crate) fn resolve_indeterminate(&mut self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.mutations_available(),
            "Runtime disconnected, read-only or unhealthy; quarantine remains"
        );
        anyhow::ensure!(
            self.applied.as_ref().is_some_and(|applied| {
                matches!(&*self.sender.borrow(), Some(SessionFeedResult::Snapshot(latest))
                    if latest.cursor.epoch == applied.cursor.epoch
                        && latest.cursor.revision == applied.cursor.revision)
            }),
            "Current canonical runtime state has not been applied; quarantine remains"
        );
        anyhow::ensure!(
            self.quarantined.remove(id),
            "Session has no indeterminate mutation to resolve"
        );
        Ok(())
    }
    pub(crate) fn namespace_blocked(&self) -> bool {
        self.pending_namespace.is_some() || self.namespace_quarantined
    }

    pub(crate) fn any_pending(&self) -> bool {
        !self.pending.is_empty()
            || !self.bulk_queue.is_empty()
            || !self.pending_creations.is_empty()
            || self.pending_namespace.is_some()
    }

    pub(crate) fn namespace_indeterminate(&self) -> bool {
        self.namespace_quarantined
    }

    pub(crate) fn can_submit_namespace(&self) -> bool {
        self.current_snapshot_applied()
            && !self.namespace_blocked()
            && self.pending.is_empty()
            && self.bulk_queue.is_empty()
            && self.pending_creations.is_empty()
            && self.quarantined.is_empty()
    }

    pub(crate) fn submit_namespace(
        &mut self,
        mutation: crate::daemon::NamespaceMutation,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.can_submit_namespace(), "Namespace change waits for current canonical state and resolution of all pending or indeterminate changes; no change submitted");
        let grant = self.grant.clone();
        let lease = grant.load(Ordering::SeqCst);
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Runtime disconnected"))?;
        let (result, receiver) = tokio::sync::oneshot::channel();
        commands
            .try_send(SessionCommand {
                request: CommandRequest::Namespace(mutation),
                lease,
                native: None,
                result,
            })
            .map_err(|_| {
                anyhow::anyhow!("Runtime command queue unavailable; no change submitted")
            })?;
        self.pending_namespace = Some(PendingNamespace {
            grant,
            lease,
            result: receiver,
            reply: None,
        });
        Ok(())
    }

    pub(crate) fn resolve_namespace_indeterminate(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.current_snapshot_applied(),
            "Current healthy canonical state has not been applied; quarantine remains"
        );
        anyhow::ensure!(
            self.namespace_quarantined,
            "Namespace has no indeterminate mutation to resolve"
        );
        self.namespace_quarantined = false;
        Ok(())
    }

    /// The current lease, when the Daemon admits writes under it.
    fn admitted_lease(&self) -> anyhow::Result<u64> {
        anyhow::ensure!(self.commands.is_some(), "the Daemon is not connected");
        let lease = self.grant.load(Ordering::SeqCst);
        anyhow::ensure!(lease & 1 == 1, "the Daemon is read-only or unhealthy");
        Ok(lease)
    }

    fn send_view_write(&self, request: CommandRequest, lease: u64) -> anyhow::Result<PendingWrite> {
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the Daemon is not connected"))?;
        let (result, receiver) = tokio::sync::oneshot::channel();
        commands
            .try_send(SessionCommand {
                request,
                lease,
                native: None,
                result,
            })
            .map_err(|_| anyhow::anyhow!("the runtime command queue is unavailable"))?;
        Ok(PendingWrite::Sent(receiver))
    }

    /// Send a sidebar grouping or sort change, or queue it behind the one in flight. Until
    /// they resolve, snapshots keep the local choice rather than reverting it to the value
    /// from before the write.
    pub(crate) fn submit_sidebar_view(
        &mut self,
        mut patch: crate::daemon::SidebarViewPatch,
    ) -> anyhow::Result<()> {
        patch.client = Some(crate::session::config::ClientKind::Tui);
        let lease = self.admitted_lease()?;
        if self.pending_sidebar_view.is_none() {
            self.pending_sidebar_view =
                Some(self.send_view_write(CommandRequest::SidebarView(patch), lease)?);
            return Ok(());
        }
        // A pick admitted under an earlier lease is stale; this one replaces it.
        let queued = self
            .queued_sidebar_view
            .take()
            .filter(|queued| Arc::ptr_eq(&queued.grant, &self.grant) && queued.lease == lease)
            .map_or_else(Default::default, |queued| queued.patch);
        self.queued_sidebar_view = Some(QueuedSidebarView {
            patch: crate::daemon::SidebarViewPatch {
                group_by: patch.group_by.or(queued.group_by),
                sort: patch.sort.or(queued.sort),
                client: patch.client,
                ..Default::default()
            },
            grant: self.grant.clone(),
            lease,
        });
        Ok(())
    }

    /// Replace the shared Custom order of rows, of Repository headers, or both.
    pub(crate) fn submit_workspace_ordering(
        &mut self,
        patch: crate::daemon::WorkspaceOrderingPatch,
    ) -> anyhow::Result<()> {
        let lease = self.admitted_lease()?;
        self.pending_ordering =
            Some(self.send_view_write(CommandRequest::WorkspaceOrdering(patch), lease)?);
        Ok(())
    }

    pub(crate) fn ordering_pending(&self) -> bool {
        self.pending_ordering.is_some()
    }

    pub(crate) fn sidebar_view_pending(&self) -> bool {
        self.pending_sidebar_view.is_some()
    }

    /// The outcome of the oldest sidebar view write once its snapshot, or one from a
    /// replacement Daemon, is applied, or its failure. `None` while it is in flight or when
    /// none was sent. A settled write sends the queued picks, if any.
    pub(crate) fn drain_sidebar_view_result(&mut self) -> Option<Result<ViewWriteSettled, String>> {
        let mut slot = self.pending_sidebar_view.take();
        let result = self.poll_write(&mut slot);
        self.pending_sidebar_view = slot;
        let result = result?.map_err(|failure| failure.to_string());
        let Some(queued) = self.queued_sidebar_view.take() else {
            return Some(result);
        };
        let sent = if Arc::ptr_eq(&queued.grant, &self.grant)
            && self.grant.load(Ordering::SeqCst) == queued.lease
        {
            self.send_view_write(CommandRequest::SidebarView(queued.patch), queued.lease)
                .map(|write| self.pending_sidebar_view = Some(write))
        } else {
            Err(anyhow::anyhow!(
                "the Daemon connection changed before the pick was sent"
            ))
        };
        match (result, sent) {
            (result, Ok(())) => Some(result),
            (Ok(_), Err(error)) => Some(Err(error.to_string())),
            (Err(failure), Err(error)) => Some(Err(format!("{failure}; {error}"))),
        }
    }

    /// [`Self::drain_sidebar_view_result`] for the shared Custom order, which tells a
    /// superseded receipt apart so the move it confirms does not continue.
    pub(crate) fn drain_workspace_ordering_result(
        &mut self,
    ) -> Option<Result<ViewWriteSettled, ViewWriteFailure>> {
        let mut slot = self.pending_ordering.take();
        let result = self.poll_write(&mut slot);
        self.pending_ordering = slot;
        result
    }

    fn poll_write(
        &self,
        slot: &mut Option<PendingWrite>,
    ) -> Option<Result<ViewWriteSettled, ViewWriteFailure>> {
        let failure = match slot.as_mut()? {
            PendingWrite::Sent(receiver) => match receiver.try_recv() {
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return None,
                Ok(Ok(reply)) => {
                    *slot = Some(PendingWrite::Committed(reply.cursor().clone()));
                    return self.poll_write(slot);
                }
                Ok(Err(
                    CommandFailure::Rejected(message)
                    | CommandFailure::CreateHookFailed(message)
                    | CommandFailure::ContainerRemovalRequired(message)
                    | CommandFailure::ContainerLeaveRequired(message),
                )) => ViewWriteFailure::Refused(message),
                Ok(Err(CommandFailure::Unknown(message))) => ViewWriteFailure::Unconfirmed(message),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    ViewWriteFailure::Unconfirmed("the runtime connection closed".to_string())
                }
            },
            PendingWrite::Committed(cursor) => {
                // A replacement Daemon's snapshot can never confirm the old epoch's receipt.
                let replaced = self
                    .applied
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.cursor.epoch != cursor.epoch);
                let settled = if replaced {
                    ViewWriteSettled::Superseded
                } else if self.receipt_applied(cursor) {
                    ViewWriteSettled::Applied(cursor.clone())
                } else {
                    return None;
                };
                *slot = None;
                return Some(Ok(settled));
            }
        };
        *slot = None;
        Some(Err(failure))
    }

    pub(crate) fn submit_request(
        &mut self,
        id: String,
        request: SessionRequest,
    ) -> anyhow::Result<()> {
        self.enqueue(id, request, None, None)
    }

    pub(crate) fn drain_namespace_result(
        &mut self,
    ) -> Option<Result<MutationReceipt<crate::daemon::NamespaceOutcome>, CommandFailure>> {
        let pending = self.pending_namespace.as_mut()?;
        // A definitive pre-submission refusal remains known even if its lease changed.
        let failure = if pending.reply.is_none() {
            match pending.result.try_recv() {
                Ok(Ok(CommandReply::Namespace(reply))) => {
                    pending.reply = Some(reply);
                    None
                }
                Ok(Ok(_)) => Some(CommandFailure::Unknown(
                    "Unexpected namespace reply; outcome unknown".into(),
                )),
                Ok(Err(error)) => Some(error),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    Some(CommandFailure::Unknown(
                        "Runtime namespace request interrupted; outcome unknown".into(),
                    ))
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
            }
        } else {
            None
        };
        let failure = failure.or_else(|| {
            (pending.grant.load(Ordering::SeqCst) != pending.lease).then(|| {
                CommandFailure::Unknown(
                    "Runtime permission changed before namespace confirmation; outcome unknown"
                        .into(),
                )
            })
        });
        if let Some(failure) = failure {
            self.namespace_quarantined = matches!(&failure, CommandFailure::Unknown(_));
            self.pending_namespace = None;
            return Some(Err(failure));
        }
        let cursor = &self.pending_namespace.as_ref()?.reply.as_ref()?.cursor;
        if !self.receipt_applied(cursor) {
            return None;
        }
        Some(Ok(self.pending_namespace.take().unwrap().reply.unwrap()))
    }

    pub(crate) fn drain_session_outcomes(&mut self) -> Vec<(String, SessionCommandOutcome)> {
        std::mem::take(&mut self.row_outcomes)
    }

    pub(crate) fn submit(&mut self, id: String, mutation: SessionMutation) -> anyhow::Result<()> {
        self.enqueue(id, SessionRequest::Mutation(mutation), None, None)
    }
    pub(crate) fn submit_diff_base(
        &mut self,
        id: String,
        base_branch: Option<String>,
    ) -> anyhow::Result<tokio::sync::oneshot::Receiver<Result<RuntimeCursor, CommandFailure>>> {
        self.enqueue(
            id.clone(),
            SessionRequest::Mutation(SessionMutation::DiffBase(
                crate::daemon::UpdateDiffBaseBody {
                    base_branch,
                    repo: None,
                    expected_generation: None,
                },
            )),
            None,
            None,
        )?;
        let (result, receiver) = tokio::sync::oneshot::channel();
        self.pending
            .get_mut(&id)
            .expect("admitted diff command")
            .diff_save = Some(result);
        Ok(receiver)
    }

    /// Admit the selection before sending any member, then pump as receipts settle.
    pub(crate) fn submit_batch(
        &mut self,
        requests: impl IntoIterator<Item = (String, SessionRequest)>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.mutations_available() && !self.namespace_blocked(),
            "Runtime disconnected or unhealthy"
        );
        let requests: Vec<_> = requests.into_iter().collect();
        let mut ids = HashSet::new();
        anyhow::ensure!(
            requests.iter().all(|(id, _)| {
                ids.insert(id.as_str())
                    && !self.quarantined.contains(id)
                    && !self.pending.contains_key(id)
                    && !self.bulk_queue.iter().any(|(queued, _)| queued == id)
            }),
            "Selection contains a session with a pending or indeterminate runtime change"
        );
        self.bulk_queue.extend(requests);
        self.pump_batch();
        Ok(())
    }

    fn pump_batch(&mut self) {
        while self.pending.len() < COMMAND_CAPACITY {
            let Some((id, mutation)) = self.bulk_queue.pop_front() else {
                break;
            };
            if !self.mutations_available() {
                self.bulk_errors.push(SessionCommandError {
                    id,
                    message: "Runtime permission revoked before bulk submission".into(),
                    marks_unread: false,
                    outcome_unknown: false,
                    removing_container: None,
                });
                self.bulk_errors
                    .extend(
                        self.bulk_queue
                            .drain(..)
                            .map(|(id, _)| SessionCommandError {
                                id,
                                message: "Runtime permission revoked before bulk submission".into(),
                                marks_unread: false,
                                outcome_unknown: false,
                                removing_container: None,
                            }),
                    );
                break;
            }
            if self
                .commands
                .as_ref()
                .is_some_and(|channel| channel.capacity() == 0)
            {
                self.bulk_queue.push_front((id, mutation));
                break;
            }
            if let Err(error) = self.enqueue(id.clone(), mutation, None, None) {
                self.bulk_errors.push(SessionCommandError {
                    id,
                    message: error.to_string(),
                    marks_unread: false,
                    outcome_unknown: false,
                    removing_container: None,
                });
            }
        }
    }
    /// Latest creation progress, once. `None` means nothing new arrived, so an
    /// idle tick costs no allocation.
    pub(crate) fn drain_progress(&mut self) -> Option<Vec<CreationProgress>> {
        if !self.progress_receiver.has_changed().unwrap_or(false) {
            return None;
        }
        self.progress_receiver.borrow_and_update().clone()
    }

    /// Submit a daemon-owned creation. `token` identifies the caller's own
    /// pending row until the daemon publishes the committed session.
    pub(crate) fn create_session(
        &mut self,
        token: String,
        body: CreateSessionBody,
    ) -> anyhow::Result<()> {
        let grant = self.grant.clone();
        let lease = grant.load(Ordering::SeqCst);
        anyhow::ensure!(
            lease & 1 == 1 && !self.namespace_blocked(),
            "Runtime disconnected, read-only, unhealthy, or namespace change pending; no change submitted"
        );
        anyhow::ensure!(
            !self.pending_creations.contains_key(&token),
            "This creation is already pending"
        );
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Runtime disconnected"))?;
        let (result, receiver) = tokio::sync::oneshot::channel();
        commands
            .try_send(SessionCommand {
                request: CommandRequest::Create(Box::new(body)),
                native: None,
                lease,
                result,
            })
            .map_err(|_| {
                anyhow::anyhow!("Runtime command queue unavailable; no change submitted")
            })?;
        self.pending_creations.insert(
            token,
            PendingCreation {
                grant,
                lease,
                result: receiver,
                receipt: None,
            },
        );
        Ok(())
    }

    /// Request deferred cancellation of a daemon creation. The acknowledgement
    /// is the daemon's, not a promise that the rollback has finished.
    pub(crate) fn cancel_creation(&mut self, id: String) -> anyhow::Result<()> {
        self.enqueue(id, SessionRequest::CancelCreation, None, None)
    }

    /// Await cancellation admission on the original authenticated runtime, not the writer queue.
    pub(crate) async fn cancel_creation_at_quit(
        &mut self,
        request_key: &str,
        daemon_id: Option<&str>,
        origin_epoch: &str,
    ) -> Result<RuntimeCursor, CommandFailure> {
        let control = self
            .quit_control
            .borrow()
            .clone()
            .filter(|control| control.epoch == origin_epoch)
            .ok_or_else(|| {
                CommandFailure::Rejected("Original creation runtime is unavailable".into())
            })?;
        let lease = control.grant.load(Ordering::SeqCst);
        if lease & 1 == 0 {
            return Err(CommandFailure::Rejected(
                "Creation cancellation permission was revoked".into(),
            ));
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut snapshots = self.receiver.clone();
        let mut progresses = self.progress_receiver.clone();
        let cancellation = async {
            let id = loop {
                if control.grant.load(Ordering::SeqCst) != lease {
                    return Err(CommandFailure::Rejected(
                        "Creation cancellation authority changed".into(),
                    ));
                }
                let latest = snapshots.borrow().clone();
                let same_epoch = matches!(&latest, Some(SessionFeedResult::Snapshot(snapshot))
                    if snapshot.cursor.epoch == origin_epoch);
                if !same_epoch {
                    return Err(CommandFailure::Rejected(
                        "Original creation runtime is unavailable".into(),
                    ));
                }
                if let Some(id) = daemon_id {
                    break id.to_owned();
                }
                if let Some(id) = progresses.borrow().as_ref().and_then(|progress| {
                    progress
                        .iter()
                        .find(|entry| entry.request_key.as_deref() == Some(request_key))
                        .map(|entry| entry.session_id.clone())
                }) {
                    break id;
                }
                if let Some(SessionFeedResult::Snapshot(snapshot)) = latest {
                    if let Some(row) = snapshot
                        .contents
                        .sessions
                        .iter()
                        .find(|row| row.idempotency_key.as_deref() == Some(request_key))
                    {
                        break row.id.clone();
                    }
                }
                tokio::select! {
                    changed = snapshots.changed() => changed.map_err(|_| CommandFailure::Unknown("Runtime closed before creation identity resolved".into()))?,
                    changed = progresses.changed() => changed.map_err(|_| CommandFailure::Unknown("Progress closed before creation identity resolved".into()))?,
                }
            };
            if control.grant.load(Ordering::SeqCst) != lease {
                return Err(CommandFailure::Rejected(
                    "Creation cancellation authority changed".into(),
                ));
            }
            control
                .client
                .cancel_creation(&id, origin_epoch)
                .await
                .map_err(CommandFailure::submitted)
        };
        tokio::time::timeout_at(deadline, cancellation)
            .await
            .unwrap_or_else(|_| {
                Err(CommandFailure::Unknown(
                    "Creation cancellation acknowledgement timed out".into(),
                ))
            })
    }

    /// Settled creations, each with the daemon's receipt or its refusal.
    pub(crate) fn drain_creation_results(
        &mut self,
    ) -> Vec<(
        String,
        Result<MutationReceipt<crate::daemon::SessionResponse>, CommandFailure>,
    )> {
        let mut settled = Vec::new();
        let applied = self.applied.as_ref();
        self.pending_creations.retain(|token, pending| {
            if pending.grant.load(Ordering::SeqCst) != pending.lease {
                settled.push((
                    token.clone(),
                    Err(CommandFailure::Unknown(
                        "runtime permission revoked; creation outcome unknown".into(),
                    )),
                ));
                return false;
            }
            if pending.receipt.is_none() {
                match pending.result.try_recv() {
                    Ok(Ok(CommandReply::Created(receipt))) => pending.receipt = Some(receipt),
                    Ok(Ok(_)) => {
                        settled.push((
                            token.clone(),
                            Err(CommandFailure::Unknown("unexpected creation reply".into())),
                        ));
                        return false;
                    }
                    Ok(Err(error)) => {
                        settled.push((token.clone(), Err(error)));
                        return false;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        settled.push((
                            token.clone(),
                            Err(CommandFailure::Unknown(
                                "runtime request interrupted; creation outcome unknown".into(),
                            )),
                        ));
                        return false;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return true,
                }
            }
            let receipt = pending.receipt.as_ref().unwrap();
            if applied.is_some_and(|snapshot| {
                snapshot.cursor.epoch == receipt.cursor.epoch
                    && snapshot.cursor.revision >= receipt.cursor.revision
            }) {
                settled.push((token.clone(), Ok(*pending.receipt.take().unwrap())));
                return false;
            }
            true
        });
        settled
    }

    /// Prepare the session's own agent pane. Readiness is confirmed by the
    /// applied snapshot's agent observation, like an auxiliary's.
    pub(crate) fn ensure_agent(
        &mut self,
        id: String,
        size: Option<(u16, u16)>,
        only_if_running: bool,
    ) -> anyhow::Result<NativePreparation> {
        self.prepare_agent(id, size, false, only_if_running)
    }

    pub(crate) fn start_agent(
        &mut self,
        id: String,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<NativePreparation> {
        self.prepare_agent(id, size, true, false)
    }

    fn prepare_agent(
        &mut self,
        id: String,
        size: Option<(u16, u16)>,
        start: bool,
        only_if_running: bool,
    ) -> anyhow::Result<NativePreparation> {
        let generation = self.native_grant.load(Ordering::SeqCst);
        anyhow::ensure!(generation & 1 == 1, "Native interaction is unavailable");
        // No row-membership check here: the applied snapshot can trail by a frame
        // while the row is already known locally, and the daemon validates the id
        // itself. Only the epoch must match, so the receipt can be fenced.
        anyhow::ensure!(
            self.applied.as_ref().is_some_and(|applied| {
                matches!(&*self.sender.borrow(), Some(SessionFeedResult::Snapshot(latest))
                    if latest.cursor.epoch == applied.cursor.epoch)
            }),
            "Runtime snapshot is not current"
        );
        let agent_origin = if start {
            None
        } else {
            self.applied_session(&id).map(|row| AgentPreparationOrigin {
                generation: row.lifecycle_generation,
                live_error: row.status == "Error"
                    && row.agent_pane.state == crate::session::PanePresence::Alive,
            })
        };
        let lease = NativeLease {
            grant: self.native_grant.clone(),
            generation,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let size = size.and_then(|(cols, rows)| {
            Some(TerminalSize {
                cols: std::num::NonZeroU16::new(cols)?,
                rows: std::num::NonZeroU16::new(rows)?,
            })
        });
        let (ready, result) = tokio::sync::oneshot::channel();
        self.enqueue(
            id,
            if start {
                SessionRequest::StartAgent { size }
            } else {
                SessionRequest::EnsureAgent {
                    size,
                    only_if_running,
                }
            },
            Some(lease.clone()),
            Some(PendingTerminal {
                target: None,
                agent_origin,
                cancelled: lease.cancelled.clone(),
                result: ready,
            }),
        )?;
        Ok(NativePreparation { lease, result })
    }

    pub(crate) fn restart_agent(
        &mut self,
        id: String,
        body: crate::daemon::RestartSessionBody,
    ) -> anyhow::Result<NativePreparation> {
        let generation = self.native_grant.load(Ordering::SeqCst);
        anyhow::ensure!(generation & 1 == 1, "Native interaction is unavailable");
        anyhow::ensure!(
            self.applied.as_ref().is_some_and(|applied| {
                matches!(&*self.sender.borrow(), Some(SessionFeedResult::Snapshot(latest))
                if latest.cursor.epoch == applied.cursor.epoch)
            }),
            "Runtime snapshot is not current"
        );
        let lease = NativeLease {
            grant: self.native_grant.clone(),
            generation,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let (ready, result) = tokio::sync::oneshot::channel();
        self.enqueue(
            id,
            SessionRequest::Mutation(SessionMutation::Restart(body)),
            Some(lease.clone()),
            Some(PendingTerminal {
                target: None,
                agent_origin: None,
                cancelled: lease.cancelled.clone(),
                result: ready,
            }),
        )?;
        Ok(NativePreparation { lease, result })
    }

    pub(crate) fn has_pending(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    pub(crate) fn has_queued(&self, id: &str) -> bool {
        self.bulk_queue.iter().any(|(queued, _)| queued == id)
    }

    pub(crate) fn ensure_auxiliary(
        &mut self,
        id: String,
        target: AuxiliaryTarget,
        size: Option<(u16, u16)>,
        adoption: Option<crate::session::LegacyToolAdoption>,
        only_if_running: bool,
    ) -> anyhow::Result<NativePreparation> {
        anyhow::ensure!(
            adoption.is_none() || matches!(&target, AuxiliaryTarget::Tool { .. }),
            "Only a tool can adopt a legacy pane"
        );
        let generation = self.native_grant.load(Ordering::SeqCst);
        anyhow::ensure!(generation & 1 == 1, "Native interaction is unavailable");
        // Only the epoch is checked at admission: the applied snapshot can trail
        // by a frame while the row is already known locally, and the daemon
        // validates the id itself. Readiness still requires a snapshot that
        // reports this target alive, which is what fences the receipt.
        anyhow::ensure!(
            self.applied.as_ref().is_some_and(|applied| {
                matches!(&*self.sender.borrow(), Some(SessionFeedResult::Snapshot(latest))
                    if latest.cursor.epoch == applied.cursor.epoch)
            }),
            "Runtime snapshot is not current"
        );
        let lease = NativeLease {
            grant: self.native_grant.clone(),
            generation,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let size = size.and_then(|(cols, rows)| {
            Some(TerminalSize {
                cols: std::num::NonZeroU16::new(cols)?,
                rows: std::num::NonZeroU16::new(rows)?,
            })
        });
        let (ready, result) = tokio::sync::oneshot::channel();
        self.enqueue(
            id,
            SessionRequest::EnsureAuxiliary {
                target: target.clone(),
                size,
                adoption,
                only_if_running,
            },
            Some(lease.clone()),
            Some(PendingTerminal {
                target: Some(target),
                agent_origin: None,
                cancelled: lease.cancelled.clone(),
                result: ready,
            }),
        )?;
        Ok(NativePreparation { lease, result })
    }

    /// Start the program of a row above the sessions, or find the running one. It belongs to no
    /// session, so it doesn't wait in a session's queue.
    pub(crate) fn open_plugin_page(
        &self,
        page: TerminalPage,
        size: Option<(u16, u16)>,
        restart: bool,
        only_if_running: bool,
    ) -> anyhow::Result<NativePreparation> {
        let generation = self.native_grant.load(Ordering::SeqCst);
        anyhow::ensure!(generation & 1 == 1, "Native interaction is unavailable");
        let client = self
            .quit_control
            .borrow()
            .as_ref()
            .map(|control| control.client.clone())
            .ok_or_else(|| anyhow::anyhow!("Runtime disconnected"))?;
        let lease = NativeLease {
            grant: self.native_grant.clone(),
            generation,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let size = size.and_then(|(cols, rows)| {
            Some(TerminalSize {
                cols: std::num::NonZeroU16::new(cols)?,
                rows: std::num::NonZeroU16::new(rows)?,
            })
        });
        let (ready, result) = tokio::sync::oneshot::channel();
        tokio::spawn(crate::task_util::supervise(
            "tui.plugin_page",
            crate::task_util::PanicPolicy::Log,
            async move {
                let opened = if page.is_home_terminal() {
                    let body = crate::daemon::HomeTerminalBody {
                        size,
                        only_if_running,
                    };
                    let shell = client.open_home_terminal(&body).await;
                    shell.map(|shell| (shell.tmux_session, shell.input_pane))
                } else {
                    let body = crate::daemon::PluginPageTerminalBody {
                        size,
                        restart,
                        only_if_running,
                    };
                    let view = client
                        .open_plugin_page_terminal(&page.plugin_id, &page.id, &body)
                        .await;
                    view.map(|view| (view.tmux_session, view.input_pane))
                };
                let opened = opened
                    .map(|(tmux_name, input_pane)| PreparedTerminal {
                        tmux_name,
                        recovery: None,
                        input_pane,
                    })
                    .map_err(|error| error.to_string());
                let _ = ready.send(opened);
            },
        ));
        Ok(NativePreparation { lease, result })
    }

    fn enqueue(
        &mut self,
        id: String,
        request: SessionRequest,
        native: Option<NativeLease>,
        terminal: Option<PendingTerminal>,
    ) -> anyhow::Result<()> {
        let (grant, lease) = match &native {
            Some(native) => (native.grant.clone(), native.generation),
            None => (self.grant.clone(), self.grant.load(Ordering::SeqCst)),
        };
        anyhow::ensure!(
            lease & 1 == 1 && grant.load(Ordering::SeqCst) == lease && !self.namespace_blocked(),
            "Runtime disconnected, read-only, unhealthy, or namespace change pending; no change submitted"
        );
        anyhow::ensure!(
            !self.quarantined.contains(&id),
            "The previous runtime change has an unknown outcome; explicitly resolve its quarantine before retrying"
        );
        anyhow::ensure!(
            self.pending.len() < COMMAND_CAPACITY,
            "Runtime command queue is full"
        );
        anyhow::ensure!(
            !self.bulk_queue.iter().any(|(queued, _)| queued == &id),
            "This session already has a queued runtime change"
        );
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Runtime disconnected"))?;
        anyhow::ensure!(
            !commands.is_closed(),
            "Runtime command queue unavailable; no change submitted"
        );
        if let Some(pending) = self.pending.get_mut(&id) {
            anyhow::ensure!(
                (pending.is_engagement || pending.superseded())
                    && pending
                        .deferred_native
                        .as_ref()
                        .is_none_or(|child| !child.native.is_valid())
                    && matches!(
                        &request,
                        SessionRequest::EnsureAgent { .. } | SessionRequest::EnsureAuxiliary { .. }
                    ),
                "This session already has a pending runtime change"
            );
            let native = native
                .ok_or_else(|| anyhow::anyhow!("Native preparation requires original authority"))?;
            let terminal = terminal
                .ok_or_else(|| anyhow::anyhow!("Native preparation requires a continuation"))?;
            anyhow::ensure!(
                native.is_valid() && pending.grant.load(Ordering::SeqCst) == pending.lease,
                "Runtime permission changed before native preparation"
            );
            let snapshot = self
                .applied
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Runtime snapshot is unavailable"))?;
            let row = snapshot
                .contents
                .sessions
                .iter()
                .find(|row| row.id == id)
                .ok_or_else(|| anyhow::anyhow!("Session is unknown to the applied runtime"))?;
            pending.deferred_native = Some(Box::new(DeferredNativePreparation {
                request,
                native,
                terminal,
                epoch: snapshot.cursor.epoch.clone(),
                profile: row.profile.clone(),
                lifecycle_generation: row.lifecycle_generation,
                created_at: row.created_at.clone(),
            }));
            return Ok(());
        }
        let (result, receiver) = tokio::sync::oneshot::channel();
        let marks_unread = matches!(&request, SessionRequest::Mutation(SessionMutation::Unread(body)) if body.unread);
        let changes_nothing = request.changes_nothing();
        // Built now, as the request moves into the command. The reply says which one it asks for.
        let consents = (request.removing_container(), request.leaving_container());
        let is_engagement = matches!(&request, SessionRequest::Mutation(SessionMutation::Access))
            || matches!(&request, SessionRequest::Mutation(SessionMutation::Unread(body)) if !body.unread);
        commands
            .try_send(SessionCommand {
                request: CommandRequest::Session {
                    id: id.clone(),
                    request,
                },
                native,
                lease,
                result,
            })
            .map_err(|_| {
                anyhow::anyhow!("Runtime command queue unavailable; no change submitted")
            })?;
        self.pending.insert(
            id,
            PendingCommand {
                grant,
                lease,
                result: receiver,
                reply: None,
                terminal,
                marks_unread,
                is_engagement,
                changes_nothing,
                consents,
                deferred_native: None,
                diff_save: None,
            },
        );
        Ok(())
    }

    pub(crate) fn current_snapshot_applied(&self) -> bool {
        self.mutations_available()
            && matches!((self.applied.as_ref(), self.receiver.borrow().as_ref()),
                (Some(applied), Some(SessionFeedResult::Snapshot(latest)))
                    if applied.cursor == latest.cursor)
    }

    pub(crate) fn receipt_applied(&self, cursor: &RuntimeCursor) -> bool {
        self.applied.as_ref().is_some_and(|snapshot| {
            snapshot.cursor.epoch == cursor.epoch && snapshot.cursor.revision >= cursor.revision
        })
    }

    pub(crate) fn applied_session(&self, id: &str) -> Option<&crate::daemon::SessionResponse> {
        self.applied
            .as_ref()?
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
    }

    pub(crate) fn applied_epoch(&self) -> Option<&str> {
        self.applied
            .as_ref()
            .map(|snapshot| snapshot.cursor.epoch.as_str())
    }

    pub(crate) fn applied_snapshot(&self) -> Option<Arc<RuntimeSnapshot>> {
        self.applied.clone()
    }

    pub(crate) fn applied_profile_missing(&self, name: &str) -> bool {
        self.applied.as_ref().is_some_and(|snapshot| {
            snapshot.contents.health == crate::daemon::RuntimeHealth::Healthy
                && !snapshot
                    .contents
                    .profiles
                    .iter()
                    .any(|profile| profile.name == name)
        })
    }

    pub(crate) fn mark_snapshot_applied(&mut self, snapshot: Arc<RuntimeSnapshot>) -> bool {
        let permissions_changed = self.applied.as_ref().is_none_or(|previous| {
            previous.contents.health != snapshot.contents.health
                || previous.contents.capabilities != snapshot.contents.capabilities
        });
        self.applied = Some(snapshot);
        permissions_changed
    }

    pub(crate) fn drain_command_errors(&mut self) -> Vec<SessionCommandError> {
        let snapshot = self.applied.as_ref();
        let mut errors = Vec::new();
        let mut unknown_ids = Vec::new();
        let latest_receiver = self.receiver.clone();
        let latest = latest_receiver.borrow();
        let namespace_blocked = self.namespace_blocked();
        let native_available = self.native_interaction_available();
        let mut deferred = Vec::new();
        let outcomes = &mut self.row_outcomes;
        let quarantined = &self.quarantined;
        self.pending.retain(|id, pending| {
            if pending.deferred_native.as_ref().is_some_and(|child| {
                !child.native.is_valid() || !native_available || namespace_blocked || quarantined.contains(id)
                    || snapshot.is_none_or(|snapshot| !child.matches(id, snapshot))
                    || !matches!(latest.as_ref(), Some(SessionFeedResult::Snapshot(snapshot)) if child.matches(id, snapshot))
            }) {
                pending.deferred_native.take().unwrap().reject("Native preparation authority or session identity changed");
            }
            if pending.reply.is_none() {
                match pending.result.try_recv() {
                    Ok(Ok(reply)) => pending.reply = Some(reply),
                    Ok(Err(error)) => {
                        if pending.in_doubt(&error) {
                            unknown_ids.push(id.clone());
                        }
                        deferred.extend(pending.successor(&error).map(|child| (id.clone(), child)));
                        pending.fail(id, error, &mut errors);
                        return false;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        let failure = pending.interrupted("runtime request interrupted");
                        if pending.in_doubt(&failure) {
                            unknown_ids.push(id.clone());
                        }
                        pending.fail(id, failure, &mut errors);
                        return false;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return true,
                }
            }
            if pending.grant.load(Ordering::SeqCst) != pending.lease {
                let failure = pending.interrupted("runtime permission changed before confirmation");
                if pending.in_doubt(&failure) {
                    unknown_ids.push(id.clone());
                }
                pending.fail(id, failure, &mut errors);
                return false;
            }
            if let (Some(reply), Some(snapshot)) = (&pending.reply, snapshot) {
                let cursor = reply.cursor();
                if cursor.epoch == snapshot.cursor.epoch
                    && cursor.revision <= snapshot.cursor.revision
                {
                    if matches!(reply, CommandReply::CommittedFailure { .. }) {
                        let Some(CommandReply::CommittedFailure { failure, .. }) = pending.reply.take() else {
                            unreachable!();
                        };
                        if pending.in_doubt(&failure) {
                            unknown_ids.push(id.clone());
                        }
                        deferred.extend(pending.successor(&failure).map(|child| (id.clone(), child)));
                        pending.fail(id, failure, &mut errors);
                        return false;
                    }
                    if pending.deferred_native.is_some()
                        && !matches!(latest.as_ref(), Some(SessionFeedResult::Snapshot(latest)) if latest.cursor == snapshot.cursor)
                    {
                        return true;
                    }
                    if let Some(terminal) = pending.terminal.take() {
                        if terminal.cancelled.load(Ordering::SeqCst) {
                            let _ = terminal.result.send(Err("Native continuation cancelled".into()));
                            deferred.extend(pending.deferred_native.take().map(|child| (id.clone(), child)));
                            return false;
                        }
                        let PendingTerminal {
                            target,
                            agent_origin,
                            result: terminal,
                            ..
                        } = terminal;
                        let mut recovery_generation = None;
                        let target_matches = snapshot
                            .contents
                            .sessions
                            .iter()
                            .find(|row| row.id == *id)
                            .is_some_and(|row| {
                                match &target {
                                    None => match reply {
                                        CommandReply::Restart(receipt) => row.lifecycle_generation == receipt.outcome.lifecycle_generation
                                            && row.profile == receipt.outcome.profile
                                            && row.agent_pane.state == crate::session::PanePresence::Alive
                                            && receipt.outcome.target.as_ref().is_some_and(|target|
                                                row.agent_pane.tmux_session.as_deref() == Some(target.tmux_session.as_str()))
                                            && status_allows_attachment(row.status.as_str()),
                                        CommandReply::Terminal(receipt) => {
                                            let identity_matches = row.lifecycle_generation
                                                == receipt.outcome.lifecycle_generation
                                                && row.profile == receipt.outcome.profile;
                                            // Recovery checks fence reuse of a running agent, not a
                                            // new launch performed by this Ensure request.
                                            let recovering = matches!(receipt.outcome.status, crate::daemon::TerminalTargetStatus::Alive)
                                                && (row.status == "Error"
                                                    || agent_origin.as_ref().is_some_and(|origin| origin.live_error));
                                            recovery_generation = recovering.then_some(receipt.outcome.lifecycle_generation);
                                            let status_ok = (recovering && row.status == "Error")
                                                || status_allows_attachment(row.status.as_str());
                                            let origin_matches = !recovering
                                                || agent_origin.as_ref().is_some_and(|origin|
                                                    origin.generation == receipt.outcome.lifecycle_generation);
                                            let pane_ok = match row.agent_pane.state {
                                                crate::session::PanePresence::Alive => {
                                                    row.agent_pane.tmux_session.as_deref()
                                                        == Some(receipt.outcome.tmux_session.as_str())
                                                }
                                                crate::session::PanePresence::Absent
                                                | crate::session::PanePresence::Unknown => {
                                                    !recovering && row.status == "Starting"
                                                }
                                                crate::session::PanePresence::Dead => false,
                                            };
                                            identity_matches && status_ok && pane_ok && origin_matches
                                        }
                                        _ => false,
                                    },
                                    Some(target) => row
                                        .auxiliary
                                        .iter()
                                        .find(|observation| observation.target == *target)
                                        .map(|observation| &observation.pane)
                                        .is_some_and(|pane| {
                                            pane.state == crate::session::PanePresence::Alive
                                                && pane.legacy_tool.is_none()
                                                && matches!(reply, CommandReply::Terminal(receipt)
                                                    if row.lifecycle_generation == receipt.outcome.lifecycle_generation
                                                        && row.profile == receipt.outcome.profile
                                                        && pane.tmux_session.as_deref()
                                                            == Some(receipt.outcome.tmux_session.as_str()))
                                        }),
                                }
                            });
                        if !target_matches {
                            let _ = terminal.send(Err(
                                "Prepared target no longer matches the applied snapshot".into(),
                            ));
                        } else {
                            let outcome = match pending.reply.take() {
                                Some(CommandReply::Terminal(receipt)) => Some(receipt.outcome),
                                Some(CommandReply::Restart(receipt)) => receipt.outcome.target,
                                _ => None,
                            };
                            let ready = outcome.ok_or("Prepared target unavailable").and_then(|outcome| {
                                let recovery = match recovery_generation {
                                    Some(generation) => {
                                        let Some(identity) = outcome.agent_pane_identity else {
                                            return Err("Could not confirm the agent process is running. Restart the session and try again.");
                                        };
                                        Some(RecoveryPane { generation, identity })
                                    }
                                    None => None,
                                };
                                Ok(PreparedTerminal {
                                    tmux_name: outcome.tmux_session,
                                    recovery,
                                    input_pane: outcome.input_pane,
                                })
                            });
                            let _ = terminal.send(ready.map_err(str::to_owned));
                        }
                    }
                    if let Some(reply) = pending.reply.take() {
                        if let Some(result) = pending.diff_save.take() {
                            let _ = result.send(Ok(reply.cursor().clone()));
                        }
                        let outcome = match reply {
                            CommandReply::Trash(receipt) => Some(SessionCommandOutcome::Trashed(receipt)),
                            CommandReply::Purge(receipt) => Some(SessionCommandOutcome::Purged(receipt)),
                            CommandReply::Restore(receipt) => Some(SessionCommandOutcome::Restored(receipt)),
                            CommandReply::Rename(receipt) => Some(SessionCommandOutcome::Renamed(receipt)),
                            CommandReply::WorktreeName(receipt) => Some(SessionCommandOutcome::WorktreeEdited(receipt)),
                            CommandReply::AttachProject(receipt) => Some(SessionCommandOutcome::ProjectAttached(receipt)),
                            _ => None,
                        };
                        if let Some(outcome) = outcome { outcomes.push((id.clone(), outcome)); }
                    }
                    if let Some(child) = pending.deferred_native.take() {
                        deferred.push((id.clone(), child));
                    }
                    return false;
                }
            }
            true
        });
        self.quarantined.extend(unknown_ids);
        for (id, child) in deferred {
            if !child.native.is_valid()
                || !self.native_interaction_available()
                || self
                    .applied
                    .as_ref()
                    .is_none_or(|snapshot| !child.matches(&id, snapshot))
            {
                child.reject("Native preparation authority or session identity changed");
                continue;
            }
            let DeferredNativePreparation {
                request,
                native,
                terminal,
                ..
            } = *child;
            // A refused enqueue drops its readiness sender; the existing native
            // continuation reports that closure rather than treating it as success.
            let _ = self.enqueue(id, request, Some(native), Some(terminal));
        }
        drop(latest);
        self.pump_batch();
        errors.append(&mut self.bulk_errors);
        errors
    }

    pub(crate) fn try_recv(&mut self) -> Result<SessionFeedResult, TryRecvError> {
        if self.receiver.has_changed().unwrap_or(false) {
            return self
                .receiver
                .borrow_and_update()
                .clone()
                .ok_or(TryRecvError::Empty);
        }
        let cached = self.receiver.borrow();
        match cached.as_ref() {
            Some(SessionFeedResult::Snapshot(snapshot))
                if self
                    .applied
                    .as_ref()
                    .is_none_or(|applied| applied.cursor != snapshot.cursor) =>
            {
                Ok(SessionFeedResult::Snapshot(snapshot.clone()))
            }
            _ => Err(TryRecvError::Empty),
        }
    }

    #[cfg(test)]
    pub(crate) fn engagement_native_driver_for_test(
        &mut self,
    ) -> impl FnMut(Result<RuntimeCursor, String>, Option<TerminalTarget>) -> Option<SessionRequest>
    {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |cursor, target| {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::Session { request, .. } = command.request else {
                panic!("expected a row command");
            };
            assert_eq!(
                target.is_some(),
                matches!(
                    &request,
                    SessionRequest::EnsureAgent { .. } | SessionRequest::EnsureAuxiliary { .. }
                )
            );
            let reply = cursor
                .map(|cursor| match target {
                    Some(outcome) => CommandReply::Terminal(MutationReceipt { cursor, outcome }),
                    None => CommandReply::Mutation(cursor),
                })
                .map_err(CommandFailure::Rejected);
            assert!(command.result.send(reply).is_ok());
            Some(request)
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal_driver_for_test(
        &mut self,
    ) -> impl FnMut(Result<MutationReceipt<TerminalTarget>, String>) {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |result| {
            let command = receiver.try_recv().expect("expected a native preparation");
            assert!(matches!(
                command.request,
                CommandRequest::Session {
                    request: SessionRequest::EnsureAuxiliary { .. },
                    ..
                }
            ));
            assert!(command
                .result
                .send(
                    result
                        .map(CommandReply::Terminal)
                        .map_err(CommandFailure::Rejected)
                )
                .is_ok());
        }
    }

    #[cfg(test)]
    pub(crate) fn legacy_tool_driver_for_test(
        &mut self,
    ) -> impl FnMut(&crate::session::LegacyToolAdoption) {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |expected| {
            let command = receiver.try_recv().expect("confirmed native preparation");
            let CommandRequest::Session {
                request: SessionRequest::EnsureAuxiliary { adoption, .. },
                ..
            } = command.request
            else {
                panic!("wrong preparation request");
            };
            assert_eq!(adoption.as_ref(), Some(expected));
            assert!(command
                .result
                .send(Err(CommandFailure::Rejected(
                    "CAS refused stale legacy identity".into()
                )))
                .is_ok());
        }
    }

    #[cfg(test)]
    pub(crate) fn restart_driver_for_test(
        &mut self,
    ) -> impl FnMut(
        Result<MutationReceipt<crate::daemon::RestartOutcome>, String>,
    ) -> Option<(String, crate::daemon::RestartSessionBody)> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |result| {
            let command = receiver.try_recv().ok()?;
            assert!(command
                .result
                .send(
                    result
                        .map(CommandReply::Restart)
                        .map_err(CommandFailure::Rejected)
                )
                .is_ok());
            let CommandRequest::Session {
                id,
                request: SessionRequest::Mutation(SessionMutation::Restart(body)),
            } = command.request
            else {
                panic!("expected restart");
            };
            Some((id, body))
        }
    }

    /// Test seam: drive the command lane and report what a real daemon would
    /// have received, without replying to a creation (it stays in flight).
    #[cfg(test)]
    pub(crate) fn creation_driver_for_test(&mut self) -> impl FnMut() -> Vec<String> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move || {
            let mut seen = Vec::new();
            while let Ok(command) = receiver.try_recv() {
                match command.request {
                    CommandRequest::Create(body) => seen.push(format!(
                        "create:{}",
                        body.idempotency_key.as_deref().unwrap_or_default()
                    )),
                    CommandRequest::Session {
                        id,
                        request: SessionRequest::CancelCreation,
                    } => {
                        seen.push(format!("cancel:{}", id));
                        let _ = command
                            .result
                            .send(Ok(CommandReply::Mutation(RuntimeCursor {
                                epoch: "test".into(),
                                revision: 1,
                            })));
                    }
                    _ => {}
                }
            }
            seen
        }
    }

    #[cfg(test)]
    pub(crate) fn creation_receipt_driver_for_test(
        &mut self,
    ) -> impl FnMut(MutationReceipt<crate::daemon::SessionResponse>) -> String {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |receipt| {
            let command = receiver.try_recv().expect("creation queued");
            let CommandRequest::Create(body) = command.request else {
                panic!("expected creation");
            };
            let key = body.idempotency_key.expect("creation idempotency identity");
            assert!(command
                .result
                .send(Ok(CommandReply::Created(Box::new(receipt))))
                .is_ok());
            key
        }
    }

    #[cfg(test)]
    pub(crate) fn creation_rejection_driver_for_test(&mut self) -> impl FnMut() -> String {
        let mut fail = self.creation_failure_driver_for_test();
        move || {
            fail(CommandFailure::Rejected("denied".into()))
                .idempotency_key
                .expect("creation idempotency identity")
        }
    }

    /// Answers the queued creation with `failure` and returns the body it was sent with.
    #[cfg(test)]
    pub(crate) fn creation_failure_driver_for_test(
        &mut self,
    ) -> impl FnMut(CommandFailure) -> CreateSessionBody {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        move |failure| {
            let command = receiver.try_recv().expect("creation queued");
            let CommandRequest::Create(body) = command.request else {
                panic!("expected creation");
            };
            assert!(command.result.send(Err(failure)).is_ok());
            *body
        }
    }

    #[cfg(test)]
    pub(crate) fn publish_progress_for_test(&self, progress: Vec<CreationProgress>) {
        self.progress.send_replace(Some(progress));
    }

    #[cfg(test)]
    pub(crate) fn command_driver_for_test(
        &mut self,
    ) -> impl FnMut(Result<RuntimeCursor, String>) -> Option<(String, SessionMutation)> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        move |result| {
            let command = receiver.try_recv().ok()?;
            assert!(command
                .result
                .send(
                    result
                        .map(CommandReply::Mutation)
                        .map_err(CommandFailure::Rejected)
                )
                .is_ok());
            let CommandRequest::Session {
                id,
                request: SessionRequest::Mutation(mutation),
            } = command.request
            else {
                panic!("expected session mutation");
            };
            Some((id, mutation))
        }
    }

    #[cfg(test)]
    pub(crate) fn capture_request_driver_for_test(
        &mut self,
    ) -> impl FnMut() -> Option<CapturedRequest> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move || {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::Session { id, request } = command.request else {
                panic!("expected a row command");
            };
            Some(CapturedRequest {
                id,
                request,
                reply: command.result,
            })
        }
    }

    #[cfg(test)]
    pub(crate) fn request_driver_for_test(
        &mut self,
    ) -> impl FnMut(Result<SessionCommandOutcome, String>) -> Option<(String, SessionRequest)> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |result| {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::Session { id, request } = command.request else {
                panic!("expected a row command");
            };
            let reply = result
                .map(|outcome| match outcome {
                    SessionCommandOutcome::Trashed(receipt) => CommandReply::Trash(receipt),
                    SessionCommandOutcome::Purged(receipt) => CommandReply::Purge(receipt),
                    SessionCommandOutcome::Restored(receipt) => CommandReply::Restore(receipt),
                    SessionCommandOutcome::Renamed(receipt) => CommandReply::Rename(receipt),
                    SessionCommandOutcome::WorktreeEdited(receipt) => {
                        CommandReply::WorktreeName(receipt)
                    }
                    SessionCommandOutcome::ProjectAttached(receipt) => {
                        CommandReply::AttachProject(receipt)
                    }
                })
                .map_err(CommandFailure::Rejected);
            assert!(command.result.send(reply).is_ok());
            Some((id, request))
        }
    }

    /// Captures shared-order and sidebar-view writes; any other command panics.
    #[cfg(test)]
    pub(crate) fn view_write_driver_for_test(
        &mut self,
    ) -> impl FnMut() -> Option<CapturedViewWrite> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        move || {
            let command = receiver.try_recv().ok()?;
            let write = match command.request {
                CommandRequest::WorkspaceOrdering(patch) => ViewWrite::Ordering(patch),
                CommandRequest::SidebarView(patch) => ViewWrite::SidebarView(patch),
                _ => panic!("expected a shared-order or sidebar-view write"),
            };
            Some(CapturedViewWrite {
                write,
                reply: command.result,
            })
        }
    }

    #[cfg(test)]
    pub(crate) fn namespace_driver_for_test(
        &mut self,
    ) -> impl FnMut(
        Result<MutationReceipt<crate::daemon::NamespaceOutcome>, String>,
    ) -> Option<crate::daemon::NamespaceMutation> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move |result| {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::Namespace(request) = command.request else {
                panic!("expected a namespace command");
            };
            assert!(command
                .result
                .send(
                    result
                        .map(CommandReply::Namespace)
                        .map_err(CommandFailure::Rejected)
                )
                .is_ok());
            Some(request)
        }
    }

    /// Takes each namespace request without replying; dropping its reply loses the outcome.
    #[cfg(test)]
    pub(crate) fn namespace_capture_for_test(
        &mut self,
    ) -> impl FnMut() -> Option<(crate::daemon::NamespaceMutation, HeldReply)> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        set_grant(&self.native_grant, true);
        move || {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::Namespace(request) = command.request else {
                panic!("expected a namespace command");
            };
            Some((request, HeldReply(command.result)))
        }
    }

    #[cfg(test)]
    pub(crate) fn sidebar_view_driver_for_test(
        &mut self,
    ) -> impl FnMut(Result<RuntimeCursor, String>) -> Option<crate::daemon::SidebarViewPatch> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<SessionCommand>(COMMAND_CAPACITY);
        self.commands = Some(sender);
        set_grant(&self.grant, true);
        move |reply| {
            let command = receiver.try_recv().ok()?;
            let CommandRequest::SidebarView(patch) = command.request else {
                panic!("expected a sidebar view command");
            };
            let reply = reply
                .map(CommandReply::Mutation)
                .map_err(CommandFailure::Rejected);
            assert!(command.result.send(reply).is_ok());
            Some(patch)
        }
    }

    #[cfg(test)]
    pub(crate) fn connect_for_test(&self, client: crate::daemon::DaemonClient) {
        set_grant(&self.native_grant, true);
        self.quit_control.send_replace(Some(QuitCancellationHandle {
            client,
            epoch: "test".into(),
            grant: self.grant.clone(),
        }));
    }

    #[cfg(test)]
    pub(crate) fn publish_for_test(&self, result: SessionFeedResult) {
        self.sender.send_replace(Some(result));
    }
    #[cfg(test)]
    pub(crate) fn seeded_for_test(result: SessionFeedResult) -> Self {
        let feed = Self::new();
        feed.sender.send_replace(Some(result));
        feed
    }

    #[cfg(test)]
    pub(crate) fn next_revision_for_test(&self) -> u64 {
        self.applied
            .as_ref()
            .map_or(2, |snapshot| snapshot.cursor.revision + 1)
    }

    #[cfg(test)]
    pub(crate) fn set_mutation_permission_for_test(&self, allowed: bool) {
        set_grant(&self.grant, allowed);
    }

    #[cfg(test)]
    pub(crate) fn set_native_permission_for_test(&self, allowed: bool) {
        set_grant(&self.native_grant, allowed);
    }

    #[cfg(test)]
    pub(crate) fn set_version_mismatch_for_test(&self, mismatch: Option<VersionMismatch>) {
        *self.version_mismatch.lock().unwrap() = mismatch;
    }

    #[cfg(test)]
    pub(crate) fn set_cityhall_for_test(&self, cityhall: bool) {
        self.cityhall.store(cityhall, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_read_only_for_test(&self, read_only: bool) {
        self.read_only.store(read_only, Ordering::SeqCst);
    }
}

impl Default for SessionFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SessionFeed {
    fn drop(&mut self) {
        set_grant(&self.grant, false);
        set_grant(&self.native_grant, false);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_input_effect_drops_a_result_revoked_while_running() {
        let lease = NativeInputLease::valid_for_test();
        let revoker = lease.clone();
        let sentinel = Arc::new(());
        let result = lease.with_valid_effect(|| {
            revoker.revoke_for_test();
            sentinel.clone()
        });
        assert!(result.is_none());
        assert_eq!(Arc::strong_count(&sentinel), 1);
    }

    /// Opening a pane whose container cannot be reached asks, though the pane's own wait ends.
    #[test]
    fn a_start_that_must_leave_its_container_asks_and_then_starts() {
        let request = SessionRequest::EnsureAgent {
            size: None,
            only_if_running: false,
        };
        let (result, mut waiting) = tokio::sync::oneshot::channel();
        let mut pending = PendingCommand {
            grant: Default::default(),
            lease: 0,
            result: tokio::sync::oneshot::channel().1,
            reply: None,
            terminal: Some(PendingTerminal {
                target: None,
                agent_origin: None,
                cancelled: Default::default(),
                result,
            }),
            marks_unread: false,
            is_engagement: false,
            changes_nothing: false,
            consents: (request.removing_container(), request.leaving_container()),
            deferred_native: None,
            diff_save: None,
        };
        let mut errors = Vec::new();
        let refused = CommandFailure::ContainerLeaveRequired("Leave it?".into());
        pending.fail("s1", refused, &mut errors);
        assert!(waiting.try_recv().unwrap().is_err());
        let asked = errors.pop().unwrap().removing_container.unwrap();
        assert!(asked.leaves_container());
        assert!(matches!(asked, SessionRequest::LeaveContainer(start)
            if matches!(*start, SessionRequest::StartAgent { .. })));
    }

    #[test]
    fn a_daemon_on_another_aoe_version_is_outdated_unless_it_is_newer() {
        use super::{compare_versions, VersionOrder::*};
        // (daemon version, this aoe, expected)
        let cases = [
            (Some("1.22.1"), "1.22.1", None),
            (Some("1.22.0"), "1.22.1", Some(Older)),
            (Some("1.21.9"), "1.22.1", Some(Older)),
            (Some("1.22.1-rc.1"), "1.22.1", Some(Older)),
            (None, "1.22.1", Some(Older)),
            (Some("not a version"), "1.22.1", Some(Older)),
            (Some("1.23.0"), "1.22.1", Some(Newer)),
        ];
        for (daemon, app, expected) in cases {
            assert_eq!(
                compare_versions(daemon, app),
                expected,
                "{daemon:?} vs {app}"
            );
        }
    }

    #[test]
    fn submitted_mutations_only_report_definitive_4xx_as_rejected() {
        use crate::daemon::DaemonClientError;
        for error in [
            DaemonClientError::Timeout,
            DaemonClientError::Transport,
            DaemonClientError::Status {
                status: reqwest::StatusCode::REQUEST_TIMEOUT,
                code: None,
                body: String::new(),
                truncated: false,
            },
            DaemonClientError::Status {
                status: reqwest::StatusCode::BAD_GATEWAY,
                code: None,
                body: String::new(),
                truncated: false,
            },
            DaemonClientError::ResponseTooLarge { limit: 10 },
            DaemonClientError::InvalidMutationReceipt,
        ] {
            assert!(matches!(
                CommandFailure::submitted(error),
                CommandFailure::Unknown(_)
            ));
        }
        assert!(matches!(
            CommandFailure::submitted(DaemonClientError::Status {
                status: reqwest::StatusCode::CONFLICT,
                code: None,
                body: String::new(),
                truncated: false,
            }),
            CommandFailure::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn unknown_mutation_quarantine_survives_reconnect_but_refusal_releases_fence() {
        let mut feed =
            SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot("test", 1)));
        feed.mark_snapshot_applied(snapshot("test", 1));
        let (commands, mut requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        feed.commands = Some(commands);
        set_grant(&feed.grant, true);

        feed.submit("unknown".into(), SessionMutation::Stop)
            .unwrap();
        requests
            .try_recv()
            .unwrap()
            .result
            .send(Err(CommandFailure::Unknown("timeout".into())))
            .unwrap();
        let errors = feed.drain_command_errors();
        assert!(errors[0].outcome_unknown);
        assert!(!feed.can_submit("unknown"));
        assert!(feed.can_submit("refused"));

        feed.submit("refused".into(), SessionMutation::Stop)
            .unwrap();
        requests
            .try_recv()
            .unwrap()
            .result
            .send(Err(CommandFailure::Rejected("conflict".into())))
            .unwrap();
        let errors = feed.drain_command_errors();
        assert!(!errors[0].outcome_unknown);
        assert!(feed.can_submit("refused"));

        feed.connect_prepared("test".into(), None);
        feed.task.take().unwrap().abort();
        set_grant(&feed.grant, true);
        assert!(!feed.can_submit("unknown"));
        feed.publish_for_test(SessionFeedResult::Snapshot(snapshot("reconnected", 2)));
        assert!(feed.resolve_indeterminate("unknown").is_err());
        feed.mark_snapshot_applied(snapshot("reconnected", 2));
        assert!(!feed.can_submit("unknown"));
        feed.resolve_indeterminate("unknown").unwrap();
        let mut driver = feed.command_driver_for_test();
        feed.submit("unknown".into(), SessionMutation::Stop)
            .unwrap();
        let (id, mutation) = driver(Ok(RuntimeCursor {
            epoch: "reconnected".into(),
            revision: 3,
        }))
        .expect("mutation submitted after explicit resolution");
        assert_eq!(id, "unknown");
        assert!(matches!(mutation, SessionMutation::Stop));
    }

    #[tokio::test]
    async fn committed_failure_fences_until_publication_and_only_unknown_outcomes_quarantine() {
        use axum::response::IntoResponse;
        for (request, code, known) in [
            (
                SessionRequest::Mutation(SessionMutation::Start(StartSessionBody::default())),
                "launch_indeterminate",
                true,
            ),
            (
                SessionRequest::Mutation(SessionMutation::Start(StartSessionBody::default())),
                "start_failed",
                false,
            ),
            (
                SessionRequest::Purge(crate::daemon::DeleteSessionBody::default()),
                "purge_failed",
                true,
            ),
            (
                SessionRequest::Mutation(SessionMutation::Start(StartSessionBody::default())),
                "managed_resume_refused",
                true,
            ),
            (
                SessionRequest::Mutation(SessionMutation::Start(StartSessionBody::default())),
                "sandbox_migration_deferred",
                true,
            ),
            (
                SessionRequest::Mutation(SessionMutation::Start(StartSessionBody::default())),
                "sandbox_migration_failed",
                true,
            ),
        ] {
            let app = axum::Router::new().fallback(move || async move {
                (
                    if matches!(code, "start_failed" | "sandbox_migration_failed") {
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        axum::http::StatusCode::CONFLICT
                    },
                    [
                        (crate::daemon::ERROR_CODE_HEADER, code),
                        (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                        (crate::daemon::RUNTIME_REVISION_HEADER, "2"),
                    ],
                    "private refusal detail",
                )
                    .into_response()
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = crate::daemon::DaemonClient::new(
                &format!("http://{}", listener.local_addr().unwrap()),
                Some("private-token"),
            )
            .unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (mut feed, requests) = feed_with_native_lane();
            let writer = tokio::spawn(run_command_writer(
                client,
                "test".into(),
                feed.grant.clone(),
                requests,
                None,
            ));
            feed.submit_request("partial".into(), request).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    assert!(feed.drain_command_errors().is_empty());
                    if feed.pending["partial"].reply.is_some() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("writer receives committed refusal");
            assert!(feed.drain_command_errors().is_empty());
            assert!(!feed.can_submit("partial"));
            let next = snapshot("test", 2);
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            feed.mark_snapshot_applied(next);
            let errors = feed.drain_command_errors();
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].outcome_unknown, !known);
            assert_eq!(feed.can_submit("partial"), known);
            if !known {
                feed.resolve_indeterminate("partial").unwrap();
                assert!(feed.can_submit("partial"));
            }
            drop(feed.commands.take());
            writer.await.unwrap();
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn a_failed_click_does_not_block_its_session() {
        let app = axum::Router::new()
            .fallback(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for click in [true, false] {
            for agent in [true, false] {
                let (mut feed, requests) = feed_with_native_lane();
                let initial = native_identity_snapshot(1);
                feed.publish_for_test(SessionFeedResult::Snapshot(initial.clone()));
                feed.mark_snapshot_applied(initial);
                let writer = tokio::spawn(run_command_writer(
                    crate::daemon::DaemonClient::new(&url, None).unwrap(),
                    "test".into(),
                    feed.grant.clone(),
                    requests,
                    None,
                ));
                let mut prepared = if agent {
                    feed.ensure_agent("session".into(), None, click)
                } else {
                    let target = AuxiliaryTarget::Host { index: 0 };
                    feed.ensure_auxiliary("session".into(), target, None, None, click)
                }
                .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while prepared.result.try_recv().is_err() {
                        feed.drain_command_errors();
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the failure arrives");
                assert_eq!(feed.can_submit("session"), click, "agent: {agent}");
                writer.abort();
            }
            for disconnected in [true, false] {
                let (mut feed, mut requests) = feed_with_native_lane();
                let initial = native_identity_snapshot(1);
                let cursor = initial.cursor.clone();
                feed.publish_for_test(SessionFeedResult::Snapshot(initial.clone()));
                feed.mark_snapshot_applied(initial);
                let _prepared = feed.ensure_agent("session".into(), None, click).unwrap();
                let command = requests.try_recv().unwrap();
                if disconnected {
                    set_grant(&feed.native_grant, false);
                    let reply = Ok(CommandReply::Mutation(cursor));
                    command.result.send(reply).unwrap();
                } else {
                    drop(command);
                }
                feed.drain_command_errors();
                let blocked = feed.quarantined.contains("session");
                assert_eq!(blocked, !click, "disconnected: {disconnected}");
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn unknown_outcome_is_sent_once_and_follows_the_next_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests: [fn() -> SessionRequest; 7] = [
            || SessionRequest::Trash {
                body: crate::daemon::TrashSessionBody {
                    kill_pane: true,
                    expected_generation: None,
                    expected_profile: None,
                },
                expected_epoch: "test".into(),
            },
            || SessionRequest::Restore {
                leave_container: false,
            },
            || SessionRequest::Purge(crate::daemon::DeleteSessionBody::default()),
            || {
                SessionRequest::Mutation(SessionMutation::Archive(
                    crate::daemon::UpdateArchiveBody {
                        archived: true,
                        kill_pane: true,
                    },
                ))
            },
            || {
                SessionRequest::Mutation(SessionMutation::Snooze(crate::daemon::UpdateSnoozeBody {
                    minutes: Some(30),
                    use_default: false,
                }))
            },
            || {
                SessionRequest::Mutation(SessionMutation::Unread(crate::daemon::UpdateUnreadBody {
                    unread: true,
                }))
            },
            || {
                SessionRequest::Mutation(SessionMutation::Pin(
                    crate::daemon::UpdatePinBody::Unscoped { pinned: true },
                ))
            },
        ];
        for request in requests {
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            let app = axum::Router::new().fallback(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::BAD_GATEWAY
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = crate::daemon::DaemonClient::new(
                &format!("http://{}", listener.local_addr().unwrap()),
                None,
            )
            .unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (mut feed, commands) = feed_with_native_lane();
            let mut instance = crate::session::Instance::new("before", "/tmp/unknown");
            instance.id = "row".into();
            instance.source_profile = "test".into();
            let row = crate::server::api::sessions::session_response_from_instance(&instance);
            let mut original = snapshot("test", 1);
            Arc::make_mut(&mut original)
                .contents
                .sessions
                .push(row.clone());
            feed.publish_for_test(SessionFeedResult::Snapshot(original.clone()));
            feed.mark_snapshot_applied(original);
            let writer = tokio::spawn(run_command_writer(
                client,
                "test".into(),
                feed.grant.clone(),
                commands,
                None,
            ));
            feed.submit_request("row".into(), request()).unwrap();
            let errors = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let errors = feed.drain_command_errors();
                    if !errors.is_empty() {
                        break errors;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("writer reports the 502");
            assert_eq!(errors.len(), 1);
            assert!(errors[0].outcome_unknown);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(!feed.can_submit("row"));

            let mut canonical = row;
            canonical.title = "after".into();
            let mut next = snapshot("test", 2);
            Arc::make_mut(&mut next).contents.sessions.push(canonical);
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            feed.mark_snapshot_applied(next);
            assert!(feed.drain_command_errors().is_empty());
            assert_eq!(feed.applied_session("row").unwrap().title, "after");
            assert!(!feed.can_submit("row"));
            feed.resolve_indeterminate("row").unwrap();
            assert!(feed.can_submit("row"));
            drop(feed.commands.take());
            writer.await.unwrap();
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "the request is never replayed"
            );
            server.abort();
            let _ = server.await;
        }
    }

    /// A feed with a live command lane, both grants open, and one revision
    /// already applied: what a native command needs to be admitted.
    fn feed_with_native_lane() -> (SessionFeed, tokio::sync::mpsc::Receiver<SessionCommand>) {
        let mut feed =
            SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot("test", 1)));
        feed.mark_snapshot_applied(snapshot("test", 1));
        let (commands, requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        feed.commands = Some(commands);
        set_grant(&feed.grant, true);
        set_grant(&feed.native_grant, true);
        (feed, requests)
    }

    fn native_identity_snapshot(revision: u64) -> Arc<RuntimeSnapshot> {
        let mut snapshot = snapshot("test", revision);
        Arc::make_mut(&mut snapshot).contents.sessions.push(serde_json::from_value(serde_json::json!({
            "id": "session", "profile": "test", "lifecycle_generation": 4,
            "created_at": "2026-01-01T00:00:00Z", "status": "Idle",
            "agent_pane": {"state": "alive", "tmux_session": "native-owned"},
            "auxiliary": [{"target": {"kind": "host", "index": 0}, "state": "alive", "tmux_session": "native-owned"}],
        })).unwrap());
        snapshot
    }

    #[test]
    fn native_ensure_waits_for_engagement_and_current_applied_authority() {
        for unread in [false, true] {
            for agent in [false, true] {
                let (mut feed, mut requests) = feed_with_native_lane();
                let initial = native_identity_snapshot(1);
                feed.publish_for_test(SessionFeedResult::Snapshot(initial.clone()));
                feed.mark_snapshot_applied(initial);
                let engagement = if unread {
                    SessionMutation::Unread(crate::daemon::UpdateUnreadBody { unread: false })
                } else {
                    SessionMutation::Access
                };
                feed.submit("session".into(), engagement).unwrap();
                let parent = requests.try_recv().unwrap();
                let mut prepared = if agent {
                    feed.ensure_agent("session".into(), Some((80, 24)), false)
                } else {
                    feed.ensure_auxiliary(
                        "session".into(),
                        AuxiliaryTarget::Host { index: 0 },
                        Some((80, 24)),
                        None,
                        false,
                    )
                }
                .unwrap();
                assert!(feed.ensure_agent("session".into(), None, false).is_err());
                assert!(feed.start_agent("session".into(), None).is_err());
                assert!(feed
                    .restart_agent("session".into(), Default::default())
                    .is_err());
                assert!(feed
                    .submit("session".into(), SessionMutation::Stop)
                    .is_err());
                assert!(
                    requests.try_recv().is_err(),
                    "native transport must wait behind engagement"
                );
                assert!(prepared.result.try_recv().is_err());
                parent
                    .result
                    .send(Ok(CommandReply::Mutation(RuntimeCursor {
                        epoch: "test".into(),
                        revision: 2,
                    })))
                    .unwrap();
                assert!(feed.drain_command_errors().is_empty());
                assert!(requests.try_recv().is_err());
                let committed = native_identity_snapshot(2);
                feed.publish_for_test(SessionFeedResult::Snapshot(committed.clone()));
                assert!(feed.drain_command_errors().is_empty());
                assert!(
                    requests.try_recv().is_err(),
                    "receipt alone is not canonical application"
                );
                let latest = native_identity_snapshot(3);
                feed.publish_for_test(SessionFeedResult::Snapshot(latest.clone()));
                feed.mark_snapshot_applied(committed);
                for _ in 0..2 {
                    assert!(feed.drain_command_errors().is_empty());
                    assert!(
                        requests.try_recv().is_err(),
                        "latest snapshot still awaits application"
                    );
                    assert!(prepared.result.try_recv().is_err());
                }
                feed.mark_snapshot_applied(latest);
                assert!(feed.drain_command_errors().is_empty());
                let native = requests
                    .try_recv()
                    .expect("one original native ensure must be promoted");
                assert!(
                    matches!(
                        &native.request,
                        CommandRequest::Session {
                            request: SessionRequest::EnsureAgent { .. },
                            ..
                        }
                    ) == agent
                );
                assert!(native.native.as_ref().unwrap().is_valid());
                assert!(requests.try_recv().is_err());
                assert!(prepared.result.try_recv().is_err());
                native
                    .result
                    .send(Ok(CommandReply::Terminal(MutationReceipt {
                        cursor: RuntimeCursor {
                            epoch: "test".into(),
                            revision: 4,
                        },
                        outcome: TerminalTarget {
                            tmux_session: "native-owned".into(),
                            status: crate::daemon::TerminalTargetStatus::Exists,
                            agent_process_confirmed: false,
                            agent_pane_id: None,
                            agent_pane_identity: None,
                            input_pane: None,
                            lifecycle_generation: 4,
                            profile: "test".into(),
                        },
                    })))
                    .unwrap();
                assert!(feed.drain_command_errors().is_empty());
                assert!(prepared.result.try_recv().is_err());
                let ready = native_identity_snapshot(4);
                feed.publish_for_test(SessionFeedResult::Snapshot(ready.clone()));
                feed.mark_snapshot_applied(ready);
                assert!(feed.drain_command_errors().is_empty());
                let ready = prepared.result.try_recv().unwrap().unwrap();
                assert_eq!(ready.tmux_name, "native-owned");
                assert!(requests.try_recv().is_err());
                assert!(feed.can_submit("session"));
            }
        }
    }

    #[test]
    fn deferred_native_ensure_never_replays_after_failure_or_authority_loss() {
        for change in [
            "rejected",
            "unknown",
            "closed",
            "committed-failure",
            "cancel",
            "permission",
            "epoch",
            "namespace",
            "profile",
            "generation",
            "birth",
            "deleted",
        ] {
            let (mut feed, mut requests) = feed_with_native_lane();
            let initial = native_identity_snapshot(1);
            feed.publish_for_test(SessionFeedResult::Snapshot(initial.clone()));
            feed.mark_snapshot_applied(initial);
            feed.submit("session".into(), SessionMutation::Access)
                .unwrap();
            let parent = requests.try_recv().unwrap();
            let mut prepared = feed
                .ensure_auxiliary(
                    "session".into(),
                    AuxiliaryTarget::Host { index: 0 },
                    None,
                    None,
                    false,
                )
                .unwrap();
            let mut next = native_identity_snapshot(2);
            match change {
                "cancel" => prepared.lease.cancel_continuation(),
                "permission" => {
                    set_grant(&feed.native_grant, false);
                    set_grant(&feed.native_grant, true);
                }
                "epoch" => {
                    Arc::make_mut(&mut next).cursor.epoch = "replacement".into();
                    set_grant(&feed.grant, false);
                    set_grant(&feed.grant, true);
                    set_grant(&feed.native_grant, false);
                    set_grant(&feed.native_grant, true);
                }
                "namespace" => feed.namespace_quarantined = true,
                "profile" => {
                    Arc::make_mut(&mut next).contents.sessions[0].profile = "replacement".into()
                }
                "generation" => {
                    Arc::make_mut(&mut next).contents.sessions[0].lifecycle_generation += 1
                }
                "birth" => {
                    Arc::make_mut(&mut next).contents.sessions[0].created_at =
                        "2026-02-01T00:00:00Z".into()
                }
                "deleted" => Arc::make_mut(&mut next).contents.sessions.clear(),
                _ => {}
            }
            if change == "closed" {
                drop(parent);
            } else {
                let cursor = RuntimeCursor {
                    epoch: "test".into(),
                    revision: 2,
                };
                let reply = match change {
                    "rejected" => Err(CommandFailure::Rejected("refused".into())),
                    "unknown" => Err(CommandFailure::Unknown("transport lost".into())),
                    "committed-failure" => Ok(CommandReply::CommittedFailure {
                        cursor,
                        failure: CommandFailure::Rejected("committed failure".into()),
                    }),
                    _ => Ok(CommandReply::Mutation(cursor)),
                };
                parent.result.send(reply).unwrap();
            }
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            feed.mark_snapshot_applied(next);
            let errors = feed.drain_command_errors();
            assert!(matches!(prepared.result.try_recv(), Ok(Err(_))), "{change}");
            assert!(
                requests.try_recv().is_err(),
                "{change}: no native request may be sent"
            );
            if matches!(change, "unknown" | "closed" | "epoch") {
                assert!(errors.is_empty(), "{change}: nobody asked for the stamp");
                assert!(!feed.quarantined.contains("session"), "{change}");
            }
            feed.namespace_quarantined = false;
            let restored = native_identity_snapshot(3);
            feed.publish_for_test(SessionFeedResult::Snapshot(restored.clone()));
            feed.mark_snapshot_applied(restored);
            feed.drain_command_errors();
            assert!(
                requests.try_recv().is_err(),
                "{change}: discarded work must not replay"
            );
        }
    }

    #[test]
    fn native_deferral_does_not_bypass_other_pending_or_queued_commands() {
        for parent in [
            SessionMutation::Stop,
            SessionMutation::Unread(crate::daemon::UpdateUnreadBody { unread: true }),
        ] {
            let (mut feed, mut requests) = feed_with_native_lane();
            let current = native_identity_snapshot(1);
            feed.publish_for_test(SessionFeedResult::Snapshot(current.clone()));
            feed.mark_snapshot_applied(current);
            feed.submit("session".into(), parent).unwrap();
            let _parent = requests.try_recv().unwrap();
            assert!(feed.ensure_agent("session".into(), None, false).is_err());
            assert!(requests.try_recv().is_err());
        }
        for parent in 0..3 {
            let (mut feed, mut requests) = feed_with_native_lane();
            let current = native_identity_snapshot(1);
            feed.publish_for_test(SessionFeedResult::Snapshot(current.clone()));
            feed.mark_snapshot_applied(current);
            let _preparation = match parent {
                0 => feed.start_agent("session".into(), None),
                1 => feed.restart_agent("session".into(), Default::default()),
                _ => feed.ensure_agent("session".into(), None, false),
            }
            .unwrap();
            let _parent = requests.try_recv().unwrap();
            assert!(feed
                .ensure_auxiliary(
                    "session".into(),
                    AuxiliaryTarget::Host { index: 0 },
                    None,
                    None,
                    false
                )
                .is_err());
            assert!(requests.try_recv().is_err());
        }
        let (mut feed, mut requests) = feed_with_native_lane();
        let current = native_identity_snapshot(1);
        feed.publish_for_test(SessionFeedResult::Snapshot(current.clone()));
        feed.mark_snapshot_applied(current);
        feed.submit("session".into(), SessionMutation::Access)
            .unwrap();
        let _parent = requests.try_recv().unwrap();
        feed.bulk_queue.push_back((
            "session".into(),
            SessionRequest::Mutation(SessionMutation::Stop),
        ));
        assert!(feed.ensure_agent("session".into(), None, false).is_err());
        assert!(requests.try_recv().is_err());
    }

    fn snapshot(epoch: &str, revision: u64) -> Arc<RuntimeSnapshot> {
        Arc::new(RuntimeSnapshot {
            cursor: RuntimeCursor {
                epoch: epoch.into(),
                revision,
            },
            contents: crate::daemon::RuntimeContents {
                health: crate::daemon::RuntimeHealth::Healthy,
                capabilities: crate::daemon::RuntimeCapabilities {
                    mutations: true,
                    native_interaction: true,
                },
                default_profile: "test".into(),
                sessions: vec![],
                profiles: vec![],
                workspace_ordering: vec![],
                placed_workspaces: vec![],
                repository_order: vec![],
                global_projects: vec![],
                sidebar_view: Default::default(),
            },
        })
    }

    #[test]
    fn bulk_selection_larger_than_command_capacity_drains_without_partial_admission() {
        let mut feed =
            SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot("test", 1)));
        feed.mark_snapshot_applied(snapshot("test", 1));
        let (sender, mut requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        feed.commands = Some(sender);
        set_grant(&feed.grant, true);
        feed.submit_batch((0..COMMAND_CAPACITY + 1).map(|index| {
            (
                format!("row-{index}"),
                SessionRequest::Mutation(SessionMutation::Stop),
            )
        }))
        .unwrap();
        assert_eq!(feed.pending.len(), COMMAND_CAPACITY);
        assert_eq!(feed.bulk_queue.len(), 1);
        assert!(feed
            .submit_batch([
                (
                    "new-row".into(),
                    SessionRequest::Mutation(SessionMutation::Stop)
                ),
                (
                    "row-0".into(),
                    SessionRequest::Mutation(SessionMutation::Stop)
                ),
            ])
            .is_err());
        assert_eq!(feed.bulk_queue.len(), 1);
        let mut submitted: Vec<_> = (0..COMMAND_CAPACITY)
            .map(|_| requests.try_recv().unwrap())
            .collect();
        assert!(requests.try_recv().is_err());
        assert!(submitted
            .pop()
            .unwrap()
            .result
            .send(Ok(CommandReply::Mutation(RuntimeCursor {
                epoch: "test".into(),
                revision: 2,
            })))
            .is_ok());
        feed.mark_snapshot_applied(snapshot("test", 2));
        assert!(feed.drain_command_errors().is_empty());
        assert_eq!(feed.pending.len(), COMMAND_CAPACITY);
        assert!(feed.bulk_queue.is_empty());
        let CommandRequest::Session { id, .. } = requests.try_recv().unwrap().request else {
            panic!("expected the queued row");
        };
        assert_eq!(id, format!("row-{COMMAND_CAPACITY}"));
    }

    #[test]
    fn local_cancellation_does_not_hide_an_unknown_native_outcome() {
        for close_reply in [false, true] {
            let (mut feed, mut requests) = feed_with_native_lane();
            let mut preparation = feed
                .restart_agent(
                    "native".into(),
                    crate::daemon::RestartSessionBody::default(),
                )
                .unwrap();
            preparation.lease.cancel_continuation();
            let command = requests.try_recv().unwrap();
            if close_reply {
                drop(command);
            } else {
                command
                    .result
                    .send(Err(CommandFailure::Unknown("transport interrupted".into())))
                    .unwrap();
            }
            let errors = feed.drain_command_errors();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].outcome_unknown);
            assert!(preparation.result.try_recv().unwrap().is_err());
            assert!(!feed.can_submit("native"));
            let next = snapshot("test", 2);
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            feed.mark_snapshot_applied(next);
            assert!(
                !feed.can_submit("native"),
                "a newer snapshot cannot resolve Unknown automatically"
            );
            feed.resolve_indeterminate("native").unwrap();
            assert!(feed.can_submit("native"));
        }
    }

    #[test]
    fn creation_receipts_wait_for_applied_same_epoch_and_survive_repeated_drains() {
        let (mut feed, mut requests) = feed_with_native_lane();
        let body =
            serde_json::from_value(serde_json::json!({"path":"/tmp", "tool":"claude"})).unwrap();
        feed.create_session("stub".into(), body).unwrap();
        let row = serde_json::from_value(
            serde_json::json!({"id":"created", "status":"Idle", "view":"structured"}),
        )
        .unwrap();
        requests
            .try_recv()
            .unwrap()
            .result
            .send(Ok(CommandReply::Created(Box::new(MutationReceipt {
                cursor: RuntimeCursor {
                    epoch: "test".into(),
                    revision: 2,
                },
                outcome: row,
            }))))
            .unwrap();
        assert!(feed.drain_creation_results().is_empty());
        feed.publish_for_test(SessionFeedResult::Snapshot(snapshot("test", 2)));
        assert!(feed.drain_creation_results().is_empty());
        feed.mark_snapshot_applied(snapshot("foreign", 99));
        assert!(feed.drain_creation_results().is_empty());
        feed.mark_snapshot_applied(snapshot("test", 2));
        let results = feed.drain_creation_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "stub");
        assert_eq!(results[0].1.as_ref().unwrap().outcome.id, "created");
        assert!(feed.drain_creation_results().is_empty());
    }

    #[tokio::test]
    async fn quit_cancellation_resolves_only_its_exact_progress_key() {
        let (seen, received) = tokio::sync::oneshot::channel();
        let seen = Arc::new(std::sync::Mutex::new(Some(seen)));
        let app = axum::Router::new().route(
            "/api/sessions/{id}/creation/cancel",
            axum::routing::post({
                let seen = seen.clone();
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().take().unwrap().send(id).unwrap();
                        (
                            [
                                (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                                (crate::daemon::RUNTIME_REVISION_HEADER, "3"),
                            ],
                            "",
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::daemon::DaemonClient::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut feed =
            SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot("test", 1)));
        set_grant(&feed.grant, true);
        feed.quit_control.send_replace(Some(QuitCancellationHandle {
            client,
            epoch: "test".into(),
            grant: feed.grant.clone(),
        }));
        let progress = feed.progress.clone();
        let mut cancelling = Box::pin(feed.cancel_creation_at_quit("exact-key", None, "test"));
        assert!(futures_util::poll!(&mut cancelling).is_pending());
        let entry = |key: &str, id: &str| {
            serde_json::from_value(serde_json::json!({
                "request_key": key, "session_id": id, "title": "same title", "profile": "test",
                "phase": "create_hooks", "command": null, "output": [], "cancelled": false,
            }))
            .unwrap()
        };
        progress.send_replace(Some(vec![entry("unrelated", "wrong")]));
        assert!(futures_util::poll!(&mut cancelling).is_pending());
        progress.send_replace(Some(vec![
            entry("unrelated", "wrong"),
            entry("exact-key", "original"),
        ]));
        assert_eq!(cancelling.await.unwrap().revision, 3);
        assert_eq!(received.await.unwrap(), "original");
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_is_sent_while_create_http_request_is_still_open() {
        use std::sync::Mutex;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        let cancelled = Arc::new(Mutex::new(Some(cancelled_tx)));
        let app = axum::Router::new()
            .route(
                "/api/sessions",
                axum::routing::post({
                    let entered = entered.clone();
                    let release = release.clone();
                    move || {
                        let entered = entered.clone();
                        let release = release.clone();
                        async move {
                            if let Some(tx) = entered.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            release.notified().await;
                            (
                                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                                "creation refused",
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/sessions/{id}/creation/cancel",
                axum::routing::post({
                    let cancelled = cancelled.clone();
                    move || {
                        let cancelled = cancelled.clone();
                        async move {
                            if let Some(tx) = cancelled.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            (
                                [
                                    (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                                    (crate::daemon::RUNTIME_REVISION_HEADER, "2"),
                                ],
                                "",
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::daemon::DaemonClient::new(&format!("http://{addr}"), None).unwrap();
        let (requests, receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let writer = tokio::spawn(run_command_writer(
            client,
            "test".into(),
            Arc::new(AtomicU64::new(1)),
            receiver,
            None,
        ));
        let (create_tx, mut create_rx) = tokio::sync::oneshot::channel();
        let body =
            serde_json::from_value(serde_json::json!({"path":"/tmp","tool":"claude"})).unwrap();
        requests
            .send(SessionCommand {
                request: CommandRequest::Create({
                    let mut body: Box<crate::daemon::CreateSessionBody> = Box::new(body);
                    body.idempotency_key = Some("stub".into());
                    body
                }),
                lease: 1,
                native: None,
                result: create_tx,
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        requests
            .send(SessionCommand {
                request: CommandRequest::Session {
                    id: "daemon-row".into(),
                    request: SessionRequest::CancelCreation,
                },
                lease: 1,
                native: None,
                result: cancel_tx,
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), cancelled_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(3), cancel_rx)
                .await
                .unwrap()
                .unwrap(),
            Ok(CommandReply::Mutation(_))
        ));
        assert!(matches!(
            create_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), create_rx)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        drop(requests);
        writer.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn rename_of_another_session_completes_while_attachment_waits() -> anyhow::Result<()> {
        use tokio::{
            sync::oneshot,
            time::{timeout, Duration},
        };
        let (entered, attach_seen) = oneshot::channel();
        let entered = Arc::new(std::sync::Mutex::new(Some(entered)));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_attach = release.clone();
        let app = axum::Router::new()
            .route(
                "/api/sessions/attaching/projects",
                axum::routing::post(move || {
                    let release = release_attach.clone();
                    let entered = entered.lock().unwrap().take().unwrap();
                    async move {
                        let _ = entered.send(());
                        release.notified().await;
                        axum::http::StatusCode::BAD_REQUEST
                    }
                }),
            )
            .route(
                "/api/sessions/other",
                axum::routing::patch(|| async {
                    (
                        [
                            (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                            (crate::daemon::RUNTIME_REVISION_HEADER, "2"),
                        ],
                        axum::Json(serde_json::json!({"outcome": {"warnings": []}})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client =
            crate::daemon::DaemonClient::new(&format!("http://{}", listener.local_addr()?), None)?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (requests, receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let writer = tokio::spawn(run_command_writer(
            client,
            "test".into(),
            Arc::new(AtomicU64::new(1)),
            receiver,
            None,
        ));
        let send = |id: &str, request| {
            let (result, reply) = oneshot::channel();
            assert!(requests
                .try_send(SessionCommand {
                    request: CommandRequest::Session {
                        id: id.into(),
                        request
                    },
                    lease: 1,
                    native: None,
                    result,
                })
                .is_ok());
            reply
        };
        let mut attach = send(
            "attaching",
            SessionRequest::AttachProject(crate::daemon::AttachProjectBody {
                project: "frontend".into(),
                attach_existing_branch: false,
                expected_profile: None,
                remove_container: false,
                leave_container: false,
            }),
        );
        let deadline = Duration::from_secs(3);
        timeout(deadline, attach_seen).await??;
        let rename = send(
            "other",
            SessionRequest::Rename(crate::daemon::RenameSessionBody {
                title: Some("New title".into()),
                group: None,
                profile: None,
                rename_branch: false,
                cli: None,
                remove_container: false,
                leave_container: false,
            }),
        );
        let renamed = timeout(deadline, rename).await;
        let attach_pending = matches!(attach.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        release.notify_one();
        let attach_refused = timeout(deadline, attach).await??;
        drop(requests);
        writer.await?;
        server.abort();
        assert!(
            matches!(renamed??, Ok(CommandReply::Rename(receipt)) if receipt.cursor.revision == 2)
        );
        assert!(attach_pending && attach_refused.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn committed_start_remains_fenced_when_pane_preparation_fails() {
        use axum::response::IntoResponse;
        for (start_refused, ensure_status, committed_revision, code) in [
            (
                false,
                axum::http::StatusCode::CONFLICT,
                Some("3"),
                "launch_indeterminate",
            ),
            (
                false,
                axum::http::StatusCode::FORBIDDEN,
                None,
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::CONFLICT,
                None,
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::OK,
                None,
                "managed_resume_refused",
            ),
            (
                true,
                axum::http::StatusCode::FORBIDDEN,
                None,
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::CONFLICT,
                Some("1"),
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::CONFLICT,
                Some("3"),
                "managed_resume_refused",
            ),
            (
                false,
                axum::http::StatusCode::CONFLICT,
                Some("3"),
                "sandbox_migration_deferred",
            ),
            (
                false,
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Some("3"),
                "sandbox_migration_failed",
            ),
        ] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let app = axum::Router::new()
                .route(
                    "/api/sessions/id/start",
                    axum::routing::post({
                        let seen = seen.clone();
                        move || {
                            seen.lock().unwrap().push("start");
                            async move {
                                if start_refused {
                                    return (axum::http::StatusCode::CONFLICT, "refused")
                                        .into_response();
                                }
                                (
                                    [
                                        (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                                        (crate::daemon::RUNTIME_REVISION_HEADER, "2"),
                                    ],
                                    "",
                                )
                                    .into_response()
                            }
                        }
                    }),
                )
                .route(
                    "/api/sessions/id/ensure",
                    axum::routing::post({
                        let seen = seen.clone();
                        move || {
                            seen.lock().unwrap().push("ensure");
                            async move {
                                if let Some(revision) = committed_revision {
                                    return (
                                        ensure_status,
                                        [
                                            (crate::daemon::ERROR_CODE_HEADER, code),
                                            (crate::daemon::RUNTIME_EPOCH_HEADER, "test"),
                                            (crate::daemon::RUNTIME_REVISION_HEADER, revision),
                                        ],
                                        "private pane refusal detail",
                                    )
                                        .into_response();
                                }
                                (
                                    ensure_status,
                                    [(crate::daemon::ERROR_CODE_HEADER, "resume_failed")],
                                    "pane preparation refused",
                                )
                                    .into_response()
                            }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = crate::daemon::DaemonClient::new(
                &format!("http://{}", listener.local_addr().unwrap()),
                None,
            )
            .unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (mut feed, mut requests) = feed_with_native_lane();
            let mut preparation = feed.start_agent("id".into(), None).unwrap();
            let mut command = requests.recv().await.unwrap();
            let (completed, completion) = tokio::sync::oneshot::channel();
            let original = std::mem::replace(&mut command.result, completed);
            let (commands, receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
            let writer = tokio::spawn(run_command_writer(
                client,
                "test".into(),
                feed.grant.clone(),
                receiver,
                None,
            ));
            commands.send(command).await.unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(3), completion)
                .await
                .unwrap()
                .unwrap();
            if let Some(revision) = committed_revision {
                assert!(matches!(&reply,
                    Ok(CommandReply::CommittedFailure { cursor, failure: CommandFailure::Rejected(_) })
                    if cursor.revision == revision.parse::<u64>().unwrap().max(2)));
            }
            original.send(reply).unwrap();
            assert!(feed.drain_command_errors().is_empty());
            if start_refused {
                assert!(preparation.result.try_recv().unwrap().is_err());
                assert!(feed.can_submit("id"));
                assert_eq!(*seen.lock().unwrap(), ["start"]);
            } else {
                assert!(matches!(
                    preparation.result.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert!(!feed.can_submit("id"));
                if committed_revision == Some("3") {
                    feed.mark_snapshot_applied(snapshot("test", 2));
                    assert!(feed.drain_command_errors().is_empty());
                    assert!(!feed.can_submit("id"));
                }
                let revision = committed_revision
                    .map(|value| value.parse::<u64>().unwrap().max(2))
                    .unwrap_or(2);
                feed.mark_snapshot_applied(snapshot("test", revision));
                let errors = feed.drain_command_errors();
                assert!(preparation.result.try_recv().unwrap().is_err());
                let unknown = committed_revision.is_none()
                    && (ensure_status.is_server_error() || ensure_status.is_success());
                assert_eq!(feed.can_submit("id"), !unknown);
                assert_eq!(errors.iter().any(|error| error.outcome_unknown), unknown);
                assert_eq!(*seen.lock().unwrap(), ["start", "ensure"]);
            }
            drop(commands);
            writer.await.unwrap();
            server.abort();
            let _ = server.await;
        }
    }

    #[test]
    fn connect_failures_classify_by_what_can_fix_them() {
        use crate::daemon::{
            DaemonIncarnation, LocalRuntimeError as E, OutdatedDaemonRemedy as R,
            PinnedProtocolSkew, RuntimeConnectionError,
        };
        use crate::tui::dialogs::DaemonAttention as A;
        let daemon = DaemonIncarnation::sample("old");
        let skew = |remedy| -> anyhow::Error {
            PinnedProtocolSkew {
                message: "full message".into(),
                summary: "Daemon protocol 3, this aoe 4".into(),
                remedy,
            }
            .into()
        };
        let cases: Vec<(anyhow::Error, Option<A>)> = vec![
            (skew(Some(R::Restart(daemon))), Some(A::Outdated(daemon))),
            (skew(Some(R::Command)), Some(A::OutdatedCommand)),
            (skew(Some(R::External)), Some(A::OutdatedManual)),
            // Restarting a newer Daemon with this binary would be a downgrade.
            (skew(None), Some(A::DaemonNewer)),
            (E::Identity.into(), None),
            (RuntimeConnectionError::Protocol.into(), None),
            (anyhow::anyhow!("connection refused"), None),
        ];
        for (error, expected) in cases {
            let label = error.to_string();
            match (classify_connect_failure(&error), expected) {
                (SessionFeedResult::Mismatched { attention, summary }, Some(want)) => {
                    assert_eq!(attention, want, "{label}");
                    assert_eq!(summary, "Daemon protocol 3, this aoe 4", "{label}");
                }
                (SessionFeedResult::Unavailable(reason), None) => assert_eq!(reason, label),
                (other, expected) => panic!("{label}: {other:?}, expected {expected:?}"),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_rejects_old_publications_and_reports_pending_outcomes() {
        let mut feed =
            SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot("old", 1)));
        feed.mark_snapshot_applied(snapshot("old", 1));
        let old_sender = feed.sender.clone();
        let (commands, mut requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        feed.commands = Some(commands);
        set_grant(&feed.grant, true);
        let body =
            serde_json::from_value(serde_json::json!({"path": "/test", "tool": "claude"})).unwrap();
        feed.create_session("pending".into(), body).unwrap();
        let pending = requests.try_recv().unwrap();

        feed.connect_prepared("test".into(), None);
        feed.task.take().unwrap().abort();
        old_sender.send_replace(Some(SessionFeedResult::Snapshot(snapshot("old", 99))));
        assert!(matches!(feed.try_recv(), Err(TryRecvError::Empty)));
        assert!(!feed.mutations_available());
        assert!(feed.applied.is_none());
        let outcomes = feed.drain_creation_results();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].0, "pending");
        assert!(
            outcomes[0].1.is_err(),
            "reconnect must not silently forget a creation"
        );
        drop(pending);
    }

    #[tokio::test]
    async fn acknowledged_change_waits_for_applied_snapshot_and_current_permission() {
        for receipt_first in [true, false] {
            for revoke in [false, true] {
                let initial = snapshot("test", 1);
                let mut feed =
                    SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(initial.clone()));
                feed.mark_snapshot_applied(initial);
                let (commands, mut requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
                feed.commands = Some(commands);
                set_grant(&feed.grant, true);
                feed.submit("session".into(), SessionMutation::Stop)
                    .unwrap();
                let mut response = Some(requests.try_recv().unwrap().result);
                let mut acknowledge = || {
                    assert!(response
                        .take()
                        .unwrap()
                        .send(Ok(CommandReply::Mutation(RuntimeCursor {
                            epoch: "test".into(),
                            revision: 2,
                        })))
                        .is_ok());
                };
                if receipt_first {
                    acknowledge();
                }
                assert!(feed.drain_command_errors().is_empty());
                assert!(!feed.can_submit("session"));
                feed.publish_for_test(SessionFeedResult::Snapshot(snapshot("test", 2)));
                assert!(feed.drain_command_errors().is_empty());
                assert!(
                    !feed.can_submit("session"),
                    "unapplied snapshot released command"
                );
                feed.mark_snapshot_applied(snapshot("another-daemon", 99));
                assert!(feed.drain_command_errors().is_empty());
                assert!(
                    !feed.can_submit("session"),
                    "foreign epoch confirmed command"
                );
                let SessionFeedResult::Snapshot(applied) = feed.try_recv().unwrap() else {
                    panic!("expected canonical snapshot");
                };
                feed.mark_snapshot_applied(applied);
                if revoke {
                    set_grant(&feed.grant, false);
                    set_grant(&feed.grant, true);
                }
                if !receipt_first {
                    assert!(feed.drain_command_errors().is_empty());
                    assert!(
                        !feed.can_submit("session"),
                        "in-flight request lost exclusion"
                    );
                    acknowledge();
                }
                let errors = feed.drain_command_errors();
                if revoke {
                    assert_eq!(errors.len(), 1);
                    assert_eq!(errors[0].id, "session");
                } else {
                    assert!(errors.is_empty());
                }
                if revoke {
                    assert!(!feed.can_submit("session"));
                } else {
                    assert!(feed.can_submit("session"));
                    feed.submit("session".into(), SessionMutation::Stop)
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn ensure_agent_accepts_a_matching_live_pane_after_a_request_error() {
        use crate::daemon::TerminalTargetStatus::{Alive as Existing, Restarted};
        use crate::session::PanePresence::{Absent, Alive, Dead};
        let same = Some("agent-4");
        let other = Some("another-agent");
        let error = ("Error", "Error");
        let cleared = ("Error", "Idle");
        let unknown = ("Unknown", "Unknown");
        let idle = ("Idle", "Idle");
        let stopped = ("Error", "Stopped");
        let deleting = ("Error", "Deleting");
        let starting = ("Error", "Starting");
        let confirmed = (true, Some("%4"));
        let unconfirmed = (false, None);
        let stale = Err("Prepared target no longer matches the applied snapshot");
        let unconfirmed_process = Err(
            "Could not confirm the agent process is running. Restart the session and try again.",
        );
        for (statuses, pane, tmux_session, generations, receipt, expected) in [
            (
                unknown,
                Alive,
                same,
                (4, 4),
                (Existing, unconfirmed),
                Ok(()),
            ),
            (idle, Alive, same, (4, 4), (Existing, unconfirmed), Ok(())),
            (stopped, Alive, same, (4, 4), (Existing, confirmed), stale),
            (stopped, Alive, same, (4, 4), (Existing, unconfirmed), stale),
            (deleting, Alive, same, (4, 4), (Existing, confirmed), stale),
            (
                unknown,
                Alive,
                other,
                (4, 4),
                (Existing, unconfirmed),
                stale,
            ),
            (unknown, Alive, same, (4, 5), (Existing, unconfirmed), stale),
            (unknown, Dead, same, (4, 4), (Existing, unconfirmed), stale),
            (
                unknown,
                Absent,
                same,
                (4, 4),
                (Existing, unconfirmed),
                stale,
            ),
            (error, Alive, same, (4, 4), (Existing, confirmed), Ok(())),
            (
                error,
                Alive,
                same,
                (4, 4),
                (Existing, (false, Some("%4"))),
                unconfirmed_process,
            ),
            (
                error,
                Alive,
                same,
                (4, 4),
                (Existing, (true, None)),
                unconfirmed_process,
            ),
            (
                starting,
                Absent,
                None,
                (5, 5),
                (Restarted, unconfirmed),
                Ok(()),
            ),
            (
                cleared,
                Alive,
                same,
                (5, 5),
                (Restarted, unconfirmed),
                Ok(()),
            ),
            (error, Alive, same, (5, 5), (Restarted, confirmed), stale),
            (error, Dead, same, (4, 4), (Existing, confirmed), stale),
            (error, Alive, other, (4, 4), (Existing, confirmed), stale),
            (error, Alive, other, (4, 4), (Existing, unconfirmed), stale),
            (error, Alive, same, (4, 5), (Existing, confirmed), stale),
            (error, Alive, same, (4, 5), (Existing, unconfirmed), stale),
            (error, Alive, same, (5, 5), (Existing, confirmed), stale),
            (error, Alive, same, (5, 5), (Existing, unconfirmed), stale),
            (cleared, Alive, same, (4, 4), (Existing, confirmed), Ok(())),
            (
                cleared,
                Alive,
                same,
                (4, 4),
                (Existing, unconfirmed),
                unconfirmed_process,
            ),
            (cleared, Alive, same, (5, 5), (Existing, confirmed), stale),
        ] {
            let (selected_status, applied_status) = statuses;
            let (receipt_generation, generation) = generations;
            let (receipt_status, (agent_process_confirmed, agent_pane_id)) = receipt;
            let row: crate::daemon::SessionResponse = serde_json::from_value(serde_json::json!({
                "id": "session",
                "profile": "test",
                "lifecycle_generation": 4,
                "status": selected_status,
                "agent_pane": {"state": "alive", "tmux_session": "agent-4"},
            }))
            .unwrap();
            let mut initial = snapshot("test", 1);
            Arc::make_mut(&mut initial).contents.sessions.push(row);
            let mut feed =
                SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(initial.clone()));
            feed.mark_snapshot_applied(initial.clone());
            let (commands, mut requests) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
            feed.commands = Some(commands);
            set_grant(&feed.native_grant, true);
            let mut prepared = feed.ensure_agent("session".into(), None, false).unwrap();
            let command = requests.try_recv().unwrap();
            command
                .result
                .send(Ok(CommandReply::Terminal(MutationReceipt {
                    cursor: RuntimeCursor {
                        epoch: "test".into(),
                        revision: 2,
                    },
                    outcome: TerminalTarget {
                        tmux_session: "agent-4".into(),
                        status: receipt_status,
                        agent_process_confirmed,
                        agent_pane_id: agent_pane_id.map(str::to_owned),
                        input_pane: None,
                        agent_pane_identity: agent_pane_id
                            .filter(|_| agent_process_confirmed)
                            .map(crate::tmux::test_helpers::test_agent_identity),
                        lifecycle_generation: receipt_generation,
                        profile: "test".into(),
                    },
                })))
                .unwrap();
            let mut next = initial;
            Arc::make_mut(&mut next).cursor.revision = 2;
            let row = &mut Arc::make_mut(&mut next).contents.sessions[0];
            row.lifecycle_generation = generation;
            row.status = applied_status.into();
            row.agent_pane.state = pane;
            row.agent_pane.tmux_session = tmux_session.map(str::to_owned);
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            assert!(feed.drain_command_errors().is_empty());
            assert!(matches!(
                prepared.result.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            feed.mark_snapshot_applied(next);
            assert!(feed.drain_command_errors().is_empty());
            let settled = prepared.result.try_recv().unwrap();
            assert_eq!(
                settled.as_ref().map(|_| ()).map_err(String::as_str),
                expected,
                "{statuses:?} {pane:?} {tmux_session:?} generations={generations:?}, confirmed={agent_process_confirmed}"
            );
        }
    }

    #[test]
    fn native_preparation_requires_current_permission_and_an_applied_live_target() {
        use crate::session::PanePresence;
        #[derive(Debug, Clone, Copy)]
        enum Invalidation {
            None,
            Cancel,
            Permission,
            Deleted,
            Profile,
            Generation,
            Presence(PanePresence),
            TargetName(Option<&'static str>),
        }
        for invalidation in [
            Invalidation::None,
            Invalidation::Cancel,
            Invalidation::Permission,
            Invalidation::Deleted,
            Invalidation::Profile,
            Invalidation::Generation,
            Invalidation::Presence(PanePresence::Absent),
            Invalidation::Presence(PanePresence::Dead),
            Invalidation::Presence(PanePresence::Unknown),
            Invalidation::TargetName(None),
            Invalidation::TargetName(Some("another-owned-target")),
        ] {
            let target = AuxiliaryTarget::Tool {
                tool_name: "shell".into(),
            };
            let mut initial = snapshot("test", 1);
            let row: crate::daemon::SessionResponse = serde_json::from_value(serde_json::json!({
                "id": "session", "profile": "test", "lifecycle_generation": 4,
                "auxiliary": [{
                    "target": target, "state": "alive",
                    "tmux_session": "daemon-owned-target"
                }]
            }))
            .unwrap();
            Arc::make_mut(&mut initial).contents.sessions.push(row);
            let mut feed =
                SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(initial.clone()));
            feed.mark_snapshot_applied(initial.clone());
            let mut respond = feed.terminal_driver_for_test();
            set_grant(&feed.native_grant, false);
            assert!(feed
                .ensure_auxiliary("session".into(), target.clone(), None, None, false)
                .is_err());
            assert!(feed.can_submit("session"));
            set_grant(&feed.native_grant, true);
            let mut prepared = feed
                .ensure_auxiliary("session".into(), target, None, None, false)
                .unwrap();
            let mut next = initial;
            Arc::make_mut(&mut next).cursor.revision = 2;
            match invalidation {
                Invalidation::None => {}
                Invalidation::Cancel => prepared.lease.cancel_continuation(),
                Invalidation::Permission => {
                    set_grant(&feed.native_grant, false);
                    set_grant(&feed.native_grant, true);
                }
                Invalidation::Deleted => Arc::make_mut(&mut next).contents.sessions.clear(),
                Invalidation::Profile => {
                    Arc::make_mut(&mut next).contents.sessions[0].profile = "other".into();
                }
                Invalidation::Generation => {
                    Arc::make_mut(&mut next).contents.sessions[0].lifecycle_generation += 1;
                }
                Invalidation::TargetName(name) => {
                    let row = &mut Arc::make_mut(&mut next).contents.sessions[0];
                    let mut value = serde_json::to_value(&*row).unwrap();
                    value["auxiliary"][0]["tmux_session"] = serde_json::json!(name);
                    *row = serde_json::from_value(value).unwrap();
                }
                Invalidation::Presence(state) => {
                    Arc::make_mut(&mut next).contents.sessions[0].auxiliary[0]
                        .pane
                        .state = state
                }
            }
            assert!(feed.drain_command_errors().is_empty());
            assert!(
                !feed.can_submit("session"),
                "in-flight exclusion: {invalidation:?}"
            );
            respond(Ok(MutationReceipt {
                cursor: RuntimeCursor {
                    epoch: "test".into(),
                    revision: 2,
                },
                outcome: TerminalTarget {
                    tmux_session: "daemon-owned-target".into(),
                    status: crate::daemon::TerminalTargetStatus::Exists,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 4,
                    profile: "test".into(),
                },
            }));
            feed.publish_for_test(SessionFeedResult::Snapshot(next.clone()));
            let errors = feed.drain_command_errors();
            if matches!(invalidation, Invalidation::Permission) {
                assert_eq!(errors.len(), 1);
                assert!(errors[0].outcome_unknown);
                assert!(prepared.result.try_recv().unwrap().is_err());
                feed.mark_snapshot_applied(next);
                assert!(feed.drain_command_errors().is_empty());
                assert!(!feed.can_submit("session"));
                continue;
            }
            assert!(errors.is_empty());
            assert!(matches!(
                prepared.result.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            feed.mark_snapshot_applied(next);
            let errors = feed.drain_command_errors();
            assert!(errors.is_empty());
            let ready = prepared.result.try_recv().unwrap();
            assert_eq!(
                ready.is_ok(),
                matches!(invalidation, Invalidation::None),
                "{invalidation:?}"
            );
            assert!(feed.can_submit("session"));
            feed.submit("session".into(), SessionMutation::Stop)
                .unwrap();
        }
    }
}
