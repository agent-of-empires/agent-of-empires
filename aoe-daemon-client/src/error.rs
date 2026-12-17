//! Fixed error discriminators shared by native clients and daemon handlers.

use reqwest::{header::HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};

pub const ERROR_CODE_HEADER: &str = "aoe-error-code";
pub const MANAGED_RESUME_CAUSE_HEADER: &str = "aoe-managed-resume-cause";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorCode {
    ReadOnly,
    ElevationRequired,
    AccessPolicyDenied,
    CityhallMode,
    LocalPluginSourceRequired,
    PluginPreviewFailed,
    /// A reserved-namespace plugin id that the featured index does not list.
    PluginReservedNamespace,
    /// A reserved-namespace candidate whose version this build has not pinned.
    PluginVersionUnpinned,
    /// A pinned version whose fetched tree hash is not the attested one.
    PluginTreeHashMismatch,
    PluginJobActive,
    PluginAlreadyInstalled,
    /// A companion extension decision named a changed plugin, or a target AoE did not install.
    AgentExtensionRefused,
    /// Another plugin operation holds the operation lock.
    AgentExtensionBusy,
    LifecycleLocked,
    TrashIncomplete,
    LifecycleSuperseded,
    /// A conditional mutation no longer identifies its selected target.
    StaleTarget,
    /// The caller selected its target under a profile the Daemon does not serve.
    ProfileMismatch,
    PendingTargetGone,
    TlsRequired,
    /// A native client did not name the Daemon's runtime protocol version.
    ProtocolMismatch,
    RuntimeEpochMismatch,
    ResumeFailed,
    /// A structured session's worker did not come up, or was lost.
    WorkerNotReady,
    LaunchIndeterminate,
    ManagedResumeRefused(ManagedResumeCause),
    StartFailed,
    SandboxLoginRequired,
    SandboxLoginUnsupported,
    BeforeStartHookFailed,
    SandboxMigrationDeferred,
    SandboxMigrationFailed,
    PurgeFailed,
    NoRevive,
    CreationTrustChanged,
    CreationCancelled,
    CreationNotPending,
    CreateHookFailed,
    CreateOutcomeUnknown,
    PinSelectionRefused,
    PinNamespaceBusy,
    OutcomeUnconfirmed,
    QueueClearNotSaved,
    /// The project path is not a directory on the Daemon host.
    WorkingDirMissing,
    /// A worktree checkout named a branch that exists neither locally nor on a remote.
    BranchNotFound,
    /// A sandbox image request named an image no profile configures.
    UnknownImage,
    AgentHooksNotApproved,
    SmartRenameSkipped,
    SmartRenameFailed,
    SmartRenameTimeout,
    GroupNotEmpty,
    /// A Group created with `sessions` must name at least one Session.
    GroupSessionsRequired,
    SessionNotRunning,
    SessionRunning,
    DuplicateSession,
    WorktreeTied,
    WorktreeNotManaged,
    WorktreeNameUnchanged,
    WorktreeEditConflict,
    /// A person's unsent text is in the terminal agent's input box.
    InputLineBusy,
    /// The terminal agent is showing a dialog of its own instead of accepting input.
    AgentBlocked,
    SessionArchived,
    SessionTrashed,
    /// A conditional diff-base write named a generation that is no longer current.
    DiffBaseSuperseded,
    SetBaseRepoRefused,
    SetBaseSelectionRefused,
    AccountSwapUnavailable,
    /// A sandboxed Session cannot switch to an agent that only runs on the host.
    HostOnlyAgentInSandbox,
    /// The same refusal, found after the Session's structured worker was already stopped.
    HostOnlyAgentWorkerStopped,
    ModelPinned,
    UnknownAgent,
    /// A sandbox image cancel named a pull that has ended; another pull of the image runs.
    PullReplaced,
    /// `sandbox.allow_image_pull` is off, so the Daemon won't pull a sandbox image for a client.
    PullDisabled,
    ProviderPluginInactive,
    ProviderCallUndeclared,
    ProviderRequestTooLarge,
    ProviderResponseTooLarge,
    ProviderNoWorker,
    ProviderWorkerGone,
    ProviderTimeout,
    ProviderSuperseded,
    ProviderMethodNotFound,
    ProviderRejected,
    ProviderQueueFull,
    /// Restore could not recreate the session's worktree.
    WorktreeRestoreFailed,
    /// The profile's default snooze duration is out of range.
    InvalidSnoozeDuration,
    SessionNotFound,
    ProjectNotFound,
    ProfileNotFound,
    InvalidMcpToggleKey,
    McpServerNotFound,
    McpServerUnsupported,
    McpServerNotOwned,
    McpServerNoLoginNeeded,
    McpProjectRequired,
    McpLoginNotFound,
    McpLoginExpired,
    McpLoginInvalid,
    McpLoginRateLimited,
    McpAuthFailed,
    TerminalSwitchRefused(TerminalSwitchReason),
}

impl ApiErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ElevationRequired => "elevation_required",
            Self::AccessPolicyDenied => "access_policy_denied",
            Self::CityhallMode => "cityhall_mode",
            Self::LocalPluginSourceRequired => "local_plugin_source_required",
            Self::PluginPreviewFailed => "preview_failed",
            Self::PluginReservedNamespace => "plugin_reserved_namespace",
            Self::PluginVersionUnpinned => "plugin_version_unpinned",
            Self::PluginTreeHashMismatch => "plugin_tree_hash_mismatch",
            Self::PluginJobActive => "plugin_job_active",
            Self::PluginAlreadyInstalled => "plugin_already_installed",
            Self::AgentExtensionRefused => "agent_extension_refused",
            Self::AgentExtensionBusy => "agent_extension_busy",
            Self::LifecycleLocked => "lifecycle_locked",
            Self::TrashIncomplete => "trash_incomplete",
            Self::LifecycleSuperseded => "lifecycle_superseded",
            Self::StaleTarget => "stale_target",
            Self::ProfileMismatch => "profile_mismatch",
            Self::PendingTargetGone => "pending_target_gone",
            Self::StartFailed => "start_failed",
            Self::SandboxMigrationDeferred => "sandbox_migration_deferred",
            Self::SandboxMigrationFailed => "sandbox_migration_failed",
            Self::PurgeFailed => "purge_failed",
            Self::TlsRequired => "tls_required",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::RuntimeEpochMismatch => "runtime_epoch_mismatch",
            Self::ResumeFailed => "resume_failed",
            Self::WorkerNotReady => "worker_not_ready",
            Self::LaunchIndeterminate => "launch_indeterminate",
            Self::ManagedResumeRefused(_) => "managed_resume_refused",
            Self::SandboxLoginRequired => "sandbox_login_required",
            Self::SandboxLoginUnsupported => "sandbox_login_unsupported",
            Self::BeforeStartHookFailed => "before_start_hook_failed",
            Self::NoRevive => "no_revive",
            Self::CreationTrustChanged => "creation_trust_changed",
            Self::CreationCancelled => "creation_cancelled",
            Self::CreationNotPending => "creation_not_pending",
            Self::CreateHookFailed => "create_hook_failed",
            Self::CreateOutcomeUnknown => "create_outcome_unknown",
            Self::PinSelectionRefused => "pin_selection_refused",
            Self::PinNamespaceBusy => "pin_namespace_busy",
            Self::OutcomeUnconfirmed => "outcome_unconfirmed",
            Self::QueueClearNotSaved => "queue_clear_not_saved",
            Self::WorkingDirMissing => "working_dir_missing",
            Self::BranchNotFound => "branch_not_found",
            Self::UnknownImage => "unknown_image",
            Self::AgentHooksNotApproved => "agent_hooks_not_approved",
            Self::SmartRenameSkipped => "smart_rename_skipped",
            Self::SmartRenameFailed => "smart_rename_failed",
            Self::SmartRenameTimeout => "smart_rename_timeout",
            Self::GroupNotEmpty => "group_not_empty",
            Self::GroupSessionsRequired => "group_sessions_required",
            Self::SessionNotRunning => "session_not_running",
            Self::SessionRunning => "session_running",
            Self::DuplicateSession => "duplicate_session",
            Self::WorktreeTied => "tied",
            Self::WorktreeNotManaged => "worktree_not_managed",
            Self::WorktreeNameUnchanged => "worktree_name_unchanged",
            Self::WorktreeEditConflict => "worktree_edit_failed",
            Self::InputLineBusy => "input_line_busy",
            Self::AgentBlocked => "agent_blocked",
            Self::SessionArchived => "session_archived",
            Self::SessionTrashed => "session_trashed",
            Self::DiffBaseSuperseded => "diff_base_superseded",
            Self::SetBaseRepoRefused => "set_base_repo_refused",
            Self::SetBaseSelectionRefused => "set_base_selection_refused",
            Self::AccountSwapUnavailable => "account_swap_unavailable",
            Self::HostOnlyAgentInSandbox => "host_only_agent_in_sandbox",
            Self::HostOnlyAgentWorkerStopped => "host_only_agent_worker_stopped",
            Self::ModelPinned => "model_pinned",
            Self::UnknownAgent => "unknown_agent",
            Self::PullReplaced => "pull_replaced",
            Self::PullDisabled => "pull_disabled",
            Self::ProviderPluginInactive => "provider_plugin_inactive",
            Self::ProviderCallUndeclared => "provider_call_undeclared",
            Self::ProviderRequestTooLarge => "provider_request_too_large",
            Self::ProviderResponseTooLarge => "provider_response_too_large",
            Self::ProviderNoWorker => "provider_no_worker",
            Self::ProviderWorkerGone => "provider_worker_gone",
            Self::ProviderTimeout => "provider_timeout",
            Self::ProviderSuperseded => "provider_superseded",
            Self::ProviderMethodNotFound => "provider_method_not_found",
            Self::ProviderRejected => "provider_rejected",
            Self::ProviderQueueFull => "provider_queue_full",
            Self::WorktreeRestoreFailed => "worktree_restore_failed",
            Self::InvalidSnoozeDuration => "invalid_snooze_duration",
            Self::SessionNotFound => "session_not_found",
            Self::ProjectNotFound => "project_not_found",
            Self::ProfileNotFound => "profile_not_found",
            Self::InvalidMcpToggleKey => "invalid_mcp_toggle_key",
            Self::McpServerNotFound => "mcp_server_not_found",
            Self::McpServerUnsupported => "mcp_server_unsupported",
            Self::McpServerNotOwned => "mcp_server_not_owned",
            Self::McpServerNoLoginNeeded => "mcp_server_no_login_needed",
            Self::McpProjectRequired => "mcp_project_required",
            Self::McpLoginNotFound => "mcp_login_not_found",
            Self::McpLoginExpired => "mcp_login_expired",
            Self::McpLoginInvalid => "mcp_login_invalid",
            Self::McpLoginRateLimited => "mcp_login_rate_limited",
            Self::McpAuthFailed => "mcp_auth_failed",
            Self::TerminalSwitchRefused(reason) => reason.as_str(),
        }
    }

    pub const fn status(self) -> StatusCode {
        match self {
            Self::ReadOnly
            | Self::ElevationRequired
            | Self::AccessPolicyDenied
            | Self::LocalPluginSourceRequired
            | Self::CityhallMode
            | Self::PullDisabled => StatusCode::FORBIDDEN,
            Self::LifecycleLocked
            | Self::TrashIncomplete
            | Self::LifecycleSuperseded
            | Self::StaleTarget
            | Self::ProfileMismatch
            | Self::RuntimeEpochMismatch
            | Self::PinNamespaceBusy
            | Self::ResumeFailed
            | Self::LaunchIndeterminate
            | Self::ManagedResumeRefused(_)
            | Self::SandboxMigrationDeferred
            | Self::PurgeFailed
            | Self::NoRevive
            | Self::CreationTrustChanged
            | Self::CreationCancelled
            | Self::CreationNotPending
            | Self::CreateOutcomeUnknown
            | Self::AgentHooksNotApproved
            | Self::PluginJobActive
            | Self::PluginAlreadyInstalled
            | Self::AgentExtensionRefused
            | Self::AgentExtensionBusy
            | Self::GroupNotEmpty
            | Self::SessionNotRunning
            | Self::SessionRunning
            | Self::DuplicateSession
            | Self::WorktreeTied
            | Self::WorktreeEditConflict
            | Self::InputLineBusy
            | Self::AgentBlocked
            | Self::SessionArchived
            | Self::SessionTrashed
            | Self::DiffBaseSuperseded
            | Self::AccountSwapUnavailable
            | Self::HostOnlyAgentInSandbox
            | Self::HostOnlyAgentWorkerStopped
            | Self::ModelPinned
            | Self::PullReplaced
            | Self::SandboxLoginRequired
            | Self::SandboxLoginUnsupported
            | Self::WorktreeRestoreFailed => StatusCode::CONFLICT,
            Self::PendingTargetGone => StatusCode::NOT_FOUND,
            Self::ProviderPluginInactive | Self::ProviderCallUndeclared => StatusCode::NOT_FOUND,
            Self::ProviderRequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::ProviderResponseTooLarge
            | Self::ProviderWorkerGone
            | Self::ProviderMethodNotFound
            | Self::ProviderRejected => StatusCode::BAD_GATEWAY,
            Self::ProviderNoWorker | Self::ProviderQueueFull => StatusCode::SERVICE_UNAVAILABLE,
            Self::ProviderTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::ProviderSuperseded => StatusCode::CONFLICT,
            Self::TlsRequired | Self::ProtocolMismatch => StatusCode::UPGRADE_REQUIRED,
            Self::CreateHookFailed
            | Self::WorkingDirMissing
            | Self::BranchNotFound
            | Self::UnknownImage
            | Self::WorktreeNotManaged
            | Self::WorktreeNameUnchanged
            | Self::SetBaseRepoRefused
            | Self::GroupSessionsRequired
            | Self::UnknownAgent
            | Self::InvalidSnoozeDuration
            | Self::InvalidMcpToggleKey
            | Self::McpServerUnsupported
            | Self::McpServerNotOwned
            | Self::McpProjectRequired
            | Self::McpLoginInvalid => StatusCode::BAD_REQUEST,
            Self::SessionNotFound
            | Self::ProjectNotFound
            | Self::ProfileNotFound
            | Self::McpServerNotFound
            | Self::McpLoginNotFound => StatusCode::NOT_FOUND,
            Self::McpLoginExpired => StatusCode::GONE,
            Self::McpLoginRateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::SmartRenameSkipped | Self::McpServerNoLoginNeeded => StatusCode::CONFLICT,
            Self::SmartRenameFailed
            | Self::PluginPreviewFailed
            | Self::PluginReservedNamespace
            | Self::PluginVersionUnpinned
            | Self::PluginTreeHashMismatch
            | Self::BeforeStartHookFailed
            | Self::McpAuthFailed => StatusCode::BAD_GATEWAY,
            Self::SmartRenameTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::StartFailed | Self::SandboxMigrationFailed | Self::QueueClearNotSaved => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::PinSelectionRefused | Self::SetBaseSelectionRefused => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::OutcomeUnconfirmed | Self::WorkerNotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::TerminalSwitchRefused(
                TerminalSwitchReason::HandoffPending | TerminalSwitchReason::ContextUnconfirmed,
            ) => StatusCode::SERVICE_UNAVAILABLE,
            Self::TerminalSwitchRefused(_) => StatusCode::CONFLICT,
        }
    }

    pub const fn sandbox_migration_message(self) -> Option<&'static str> {
        match self {
            Self::SandboxMigrationDeferred => Some(
                "Sandbox migration is pending. Stop other sandbox users, then retry. For bulk migration, stop the daemon and run `aoe migrate`.",
            ),
            Self::SandboxMigrationFailed => Some(
                "Sandbox migration failed. Apply the canonical state and check daemon logs before retrying.",
            ),
            _ => None,
        }
    }

    pub const fn header(self) -> [(&'static str, &'static str); 1] {
        [(ERROR_CODE_HEADER, self.as_str())]
    }

    /// Reject ambiguity and mismatched status or endpoint before assigning meaning.
    pub fn from_headers(
        status: StatusCode,
        headers: &HeaderMap,
        resolving_pending_target: bool,
    ) -> Option<Self> {
        let mut values = headers.get_all(ERROR_CODE_HEADER).iter();
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        let code = match value.as_bytes() {
            b"read_only" => Self::ReadOnly,
            b"elevation_required" => Self::ElevationRequired,
            b"access_policy_denied" => Self::AccessPolicyDenied,
            b"cityhall_mode" => Self::CityhallMode,
            b"local_plugin_source_required" => Self::LocalPluginSourceRequired,
            b"preview_failed" => Self::PluginPreviewFailed,
            b"plugin_reserved_namespace" => Self::PluginReservedNamespace,
            b"plugin_version_unpinned" => Self::PluginVersionUnpinned,
            b"plugin_tree_hash_mismatch" => Self::PluginTreeHashMismatch,
            b"plugin_job_active" => Self::PluginJobActive,
            b"plugin_already_installed" => Self::PluginAlreadyInstalled,
            b"agent_extension_refused" => Self::AgentExtensionRefused,
            b"agent_extension_busy" => Self::AgentExtensionBusy,
            b"lifecycle_locked" => Self::LifecycleLocked,
            b"trash_incomplete" => Self::TrashIncomplete,
            b"lifecycle_superseded" => Self::LifecycleSuperseded,
            b"stale_target" => Self::StaleTarget,
            b"profile_mismatch" => Self::ProfileMismatch,
            b"pending_target_gone" if resolving_pending_target => Self::PendingTargetGone,
            b"tls_required" => Self::TlsRequired,
            b"protocol_mismatch" => Self::ProtocolMismatch,
            b"runtime_epoch_mismatch" => Self::RuntimeEpochMismatch,
            b"create_outcome_unknown" => Self::CreateOutcomeUnknown,
            b"pin_selection_refused" => Self::PinSelectionRefused,
            b"pin_namespace_busy" => Self::PinNamespaceBusy,
            b"outcome_unconfirmed" => Self::OutcomeUnconfirmed,
            b"queue_clear_not_saved" => Self::QueueClearNotSaved,
            b"agent_hooks_not_approved" => Self::AgentHooksNotApproved,
            b"resume_failed" => Self::ResumeFailed,
            b"worker_not_ready" => Self::WorkerNotReady,
            b"launch_indeterminate" => Self::LaunchIndeterminate,
            b"managed_resume_refused" => Self::ManagedResumeRefused(managed_resume_cause(headers)),
            b"no_revive" => Self::NoRevive,
            b"creation_trust_changed" => Self::CreationTrustChanged,
            b"creation_cancelled" => Self::CreationCancelled,
            b"start_failed" => Self::StartFailed,
            b"sandbox_login_required" => Self::SandboxLoginRequired,
            b"sandbox_login_unsupported" => Self::SandboxLoginUnsupported,
            b"before_start_hook_failed" => Self::BeforeStartHookFailed,
            b"sandbox_migration_deferred" => Self::SandboxMigrationDeferred,
            b"sandbox_migration_failed" => Self::SandboxMigrationFailed,
            b"purge_failed" => Self::PurgeFailed,
            b"creation_not_pending" => Self::CreationNotPending,
            b"create_hook_failed" => Self::CreateHookFailed,
            b"working_dir_missing" => Self::WorkingDirMissing,
            b"branch_not_found" => Self::BranchNotFound,
            b"unknown_image" => Self::UnknownImage,
            b"smart_rename_skipped" => Self::SmartRenameSkipped,
            b"smart_rename_failed" => Self::SmartRenameFailed,
            b"smart_rename_timeout" => Self::SmartRenameTimeout,
            b"group_not_empty" => Self::GroupNotEmpty,
            b"group_sessions_required" => Self::GroupSessionsRequired,
            b"session_not_running" => Self::SessionNotRunning,
            b"session_running" => Self::SessionRunning,
            b"duplicate_session" => Self::DuplicateSession,
            b"tied" => Self::WorktreeTied,
            b"worktree_not_managed" => Self::WorktreeNotManaged,
            b"worktree_name_unchanged" => Self::WorktreeNameUnchanged,
            b"worktree_edit_failed" => Self::WorktreeEditConflict,
            b"input_line_busy" => Self::InputLineBusy,
            b"agent_blocked" => Self::AgentBlocked,
            b"session_archived" => Self::SessionArchived,
            b"session_trashed" => Self::SessionTrashed,
            b"diff_base_superseded" => Self::DiffBaseSuperseded,
            b"set_base_repo_refused" => Self::SetBaseRepoRefused,
            b"set_base_selection_refused" => Self::SetBaseSelectionRefused,
            b"account_swap_unavailable" => Self::AccountSwapUnavailable,
            b"host_only_agent_in_sandbox" => Self::HostOnlyAgentInSandbox,
            b"host_only_agent_worker_stopped" => Self::HostOnlyAgentWorkerStopped,
            b"model_pinned" => Self::ModelPinned,
            b"unknown_agent" => Self::UnknownAgent,
            b"pull_replaced" => Self::PullReplaced,
            b"pull_disabled" => Self::PullDisabled,
            b"provider_plugin_inactive" => Self::ProviderPluginInactive,
            b"provider_call_undeclared" => Self::ProviderCallUndeclared,
            b"provider_request_too_large" => Self::ProviderRequestTooLarge,
            b"provider_response_too_large" => Self::ProviderResponseTooLarge,
            b"provider_no_worker" => Self::ProviderNoWorker,
            b"provider_worker_gone" => Self::ProviderWorkerGone,
            b"provider_timeout" => Self::ProviderTimeout,
            b"provider_superseded" => Self::ProviderSuperseded,
            b"provider_method_not_found" => Self::ProviderMethodNotFound,
            b"provider_rejected" => Self::ProviderRejected,
            b"provider_queue_full" => Self::ProviderQueueFull,
            b"worktree_restore_failed" => Self::WorktreeRestoreFailed,
            b"invalid_snooze_duration" => Self::InvalidSnoozeDuration,
            b"session_not_found" => Self::SessionNotFound,
            b"project_not_found" => Self::ProjectNotFound,
            b"profile_not_found" => Self::ProfileNotFound,
            b"invalid_mcp_toggle_key" => Self::InvalidMcpToggleKey,
            b"mcp_server_not_found" => Self::McpServerNotFound,
            b"mcp_server_unsupported" => Self::McpServerUnsupported,
            b"mcp_server_not_owned" => Self::McpServerNotOwned,
            b"mcp_server_no_login_needed" => Self::McpServerNoLoginNeeded,
            b"mcp_project_required" => Self::McpProjectRequired,
            b"mcp_login_not_found" => Self::McpLoginNotFound,
            b"mcp_login_expired" => Self::McpLoginExpired,
            b"mcp_login_invalid" => Self::McpLoginInvalid,
            b"mcp_login_rate_limited" => Self::McpLoginRateLimited,
            b"mcp_auth_failed" => Self::McpAuthFailed,
            other => Self::TerminalSwitchRefused(
                TerminalSwitchReason::ALL
                    .into_iter()
                    .find(|reason| reason.as_str().as_bytes() == other)?,
            ),
        };
        (status == code.status()).then_some(code)
    }
}

fn managed_resume_cause(headers: &HeaderMap) -> ManagedResumeCause {
    let mut values = headers.get_all(MANAGED_RESUME_CAUSE_HEADER).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => match value.as_bytes() {
            b"wrapper_contract_required" => ManagedResumeCause::WrapperContractRequired,
            b"unsupported_managed_arguments" => ManagedResumeCause::UnsupportedManagedArguments,
            b"opencode_schema_unattested" => ManagedResumeCause::OpenCodeSchemaUnattested,
            b"pi_transcript_binding_required" => ManagedResumeCause::PiTranscriptBindingRequired,
            b"pi_pinned_fork_unsupported" => ManagedResumeCause::PiPinnedForkUnsupported,
            b"omp_transcript_binding_required" => ManagedResumeCause::OmpTranscriptBindingRequired,
            b"codex_conversation_unverified" => ManagedResumeCause::CodexConversationUnverified,
            _ => ManagedResumeCause::ExecutionContextUnattested,
        },
        _ => ManagedResumeCause::ExecutionContextUnattested,
    }
}

macro_rules! fresh_recovery_footer {
    () => {
        concat!(
            "Or choose fresh (abandons this AoE association):\n",
            "aoe session set-session-id <session> \"\"\n",
            "Then start/restart; old history is not deleted or recovered."
        )
    };
}

macro_rules! recovery_message {
    ($reason:literal) => {
        concat!(
            $reason,
            "\nConversation preserved. Restore original context, then retry:\n",
            "aoe session set-session-id <session> <native-id>\n",
            "Use --store with the exact store/transcript where required.\n",
            fresh_recovery_footer!()
        )
    };
}

macro_rules! transcript_recovery_message {
    ($agent:literal) => {
        concat!(
            "Managed resume refused: ",
            $agent,
            " transcript file is not bound.\n",
            "The native session ID alone is not enough to authorize resume.\n",
            "This refusal does not delete the saved conversation.\n",
            "Manual transcript rebinding is not supported for sandboxed sessions.\n",
            "If store routing changed, restore the original store configuration.\n",
            "For host sessions, bind the exact existing transcript file:\n",
            "aoe session set-session-id <session> <native-id> --store /absolute/path/to/transcript.jsonl\n",
            "For ",
            $agent,
            ", --store must name the file, not its directory.\n",
            fresh_recovery_footer!()
        )
    };
}

/// Finite reasons safe to present without exposing native diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManagedResumeCause {
    #[error("wrapper execution contract is missing")]
    WrapperContractRequired,
    #[error("managed command or arguments cannot be attested")]
    UnsupportedManagedArguments,
    #[error("OpenCode session schema cannot be attested")]
    OpenCodeSchemaUnattested,
    #[error("Pi exact transcript binding is missing")]
    PiTranscriptBindingRequired,
    #[error("Pi fork needs a host pi on PATH that supports --fork and --session-id")]
    PiPinnedForkUnsupported,
    #[error("OMP exact transcript binding is missing")]
    OmpTranscriptBindingRequired,
    #[error("Codex conversation cannot be verified in this context")]
    CodexConversationUnverified,
    #[error("native execution context cannot be attested")]
    ExecutionContextUnattested,
}

impl ManagedResumeCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WrapperContractRequired => "wrapper_contract_required",
            Self::UnsupportedManagedArguments => "unsupported_managed_arguments",
            Self::OpenCodeSchemaUnattested => "opencode_schema_unattested",
            Self::PiTranscriptBindingRequired => "pi_transcript_binding_required",
            Self::PiPinnedForkUnsupported => "pi_pinned_fork_unsupported",
            Self::OmpTranscriptBindingRequired => "omp_transcript_binding_required",
            Self::CodexConversationUnverified => "codex_conversation_unverified",
            Self::ExecutionContextUnattested => "execution_context_unattested",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::WrapperContractRequired => recovery_message!(
                "Managed resume refused: wrapper contract missing.\n\
                 Restore truthful session.agent_execution_as and\n\
                 session.agent_config_dir in trusted global/profile config.\n\
                 Both must match the original agent and store."
            ),
            Self::UnsupportedManagedArguments => recovery_message!(
                "Managed resume refused: unsupported command or arguments.\n\
                 Remove native selectors and unsupported context overrides."
            ),
            Self::OpenCodeSchemaUnattested => recovery_message!(
                "Managed resume refused: OpenCode schema cannot be attested.\n\
                 Restore a verified release/build and its original database."
            ),
            Self::PiTranscriptBindingRequired => transcript_recovery_message!("Pi"),
            Self::PiPinnedForkUnsupported => {
                "Pi fork needs a host pi on PATH that supports --fork and --session-id"
            }
            Self::OmpTranscriptBindingRequired => transcript_recovery_message!("OMP"),
            Self::CodexConversationUnverified => concat!(
                "Managed resume refused: cannot verify this Codex conversation here.\n",
                "It needs a rollout recording this ID and project, in a sandbox's private store\n",
                "or on a host session with no session.agent_config_dir, Codex profile, or\n",
                "alternate store routing. A store over AoE's scan limit cannot be verified.\n",
                "Conversation preserved. Restore that context, then retry.\n",
                "Or copy agent_session_id from aoe session show <session> --json and\n",
                "continue inside Codex (AoE drops this association):\n",
                "aoe session set-session-id <session> \"\"\n",
                "Restart, then run /resume <native-id> once Codex is idle."
            ),
            Self::ExecutionContextUnattested => recovery_message!(
                "Managed resume refused: execution context cannot be attested.\n\
                 Restore the original agent configuration and store."
            ),
        }
    }
}

/// Why a switch to Terminal view starts fresh, can't happen yet, or continues a
/// conversation other than the one in Structured view. Also the `AoE-Error-Code`
/// of a refused switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSwitchReason {
    AgentNotResumable,
    NoConversationYet,
    /// With `continues`: Structured view has no conversation yet, so the switch
    /// resumes the Session's earlier one, from before Structured view.
    EarlierConversation,
    ConversationNotBound,
    Sandboxed,
    HandoffPending,
    NoTerminalTool,
    ContextUnconfirmed,
    /// Refusal only: the Session changed during the switch.
    SessionChanged,
    /// Refusal only: the switch would no longer do what the request expected.
    PlanChanged,
    /// Check only: the Session isn't in Structured view.
    NotStructured,
    /// With `command_decides`: the launch command carries a native session selector.
    CommandSelectsConversation,
    /// With `blocked`: the command's native session selector and AoE's own conversation
    /// would both reach the launch, which refuses them together.
    CommandSelectorConflict,
    /// Refusal only: a sandboxed Session's container did not start, so the switch never began.
    SandboxStartFailed,
    /// With `starts_fresh`: the Session stores a conversation that Terminal view would resume,
    /// but its launch cannot attest it, so only a `fresh` switch replaces it.
    ResumeUnverifiable,
}

impl TerminalSwitchReason {
    pub const ALL: [Self; 15] = [
        Self::AgentNotResumable,
        Self::NoConversationYet,
        Self::EarlierConversation,
        Self::ConversationNotBound,
        Self::Sandboxed,
        Self::HandoffPending,
        Self::NoTerminalTool,
        Self::ContextUnconfirmed,
        Self::SessionChanged,
        Self::PlanChanged,
        Self::NotStructured,
        Self::CommandSelectsConversation,
        Self::CommandSelectorConflict,
        Self::SandboxStartFailed,
        Self::ResumeUnverifiable,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgentNotResumable => "agent_not_resumable",
            Self::NoConversationYet => "no_conversation_yet",
            Self::EarlierConversation => "earlier_conversation",
            Self::ConversationNotBound => "conversation_not_bound",
            Self::Sandboxed => "sandboxed",
            Self::HandoffPending => "handoff_pending",
            Self::NoTerminalTool => "no_terminal_tool",
            Self::ContextUnconfirmed => "context_unconfirmed",
            Self::SessionChanged => "session_changed",
            Self::PlanChanged => "plan_changed",
            Self::NotStructured => "not_structured",
            Self::CommandSelectsConversation => "command_selects_conversation",
            Self::CommandSelectorConflict => "command_selector_conflict",
            Self::SandboxStartFailed => "sandbox_start_failed",
            Self::ResumeUnverifiable => "resume_unverifiable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn error_classification_rejects_ambiguous_or_out_of_context_headers() {
        for (status, value, resolving, expected) in [
            (
                StatusCode::FORBIDDEN,
                "read_only",
                false,
                Some(ApiErrorCode::ReadOnly),
            ),
            (StatusCode::CONFLICT, "read_only", false, None),
            (
                StatusCode::FORBIDDEN,
                "elevation_required",
                false,
                Some(ApiErrorCode::ElevationRequired),
            ),
            (StatusCode::UNAUTHORIZED, "elevation_required", false, None),
            (
                StatusCode::FORBIDDEN,
                "elevation_required, read_only",
                false,
                None,
            ),
            (
                StatusCode::FORBIDDEN,
                "read_only, cityhall_mode",
                false,
                None,
            ),
            (StatusCode::FORBIDDEN, "READ_ONLY", false, None),
            (StatusCode::NOT_FOUND, "pending_target_gone", false, None),
            (
                StatusCode::NOT_FOUND,
                "pending_target_gone",
                true,
                Some(ApiErrorCode::PendingTargetGone),
            ),
            (
                StatusCode::CONFLICT,
                "runtime_epoch_mismatch",
                false,
                Some(ApiErrorCode::RuntimeEpochMismatch),
            ),
            (
                StatusCode::CONFLICT,
                "no_revive",
                false,
                Some(ApiErrorCode::NoRevive),
            ),
            (StatusCode::FORBIDDEN, "no_revive", false, None),
            (
                StatusCode::CONFLICT,
                "profile_mismatch",
                false,
                Some(ApiErrorCode::ProfileMismatch),
            ),
            (
                StatusCode::CONFLICT,
                "lifecycle_superseded",
                false,
                Some(ApiErrorCode::LifecycleSuperseded),
            ),
            (
                StatusCode::CONFLICT,
                "stale_target",
                false,
                Some(ApiErrorCode::StaleTarget),
            ),
            (
                StatusCode::CONFLICT,
                "session_not_running",
                false,
                Some(ApiErrorCode::SessionNotRunning),
            ),
            (
                StatusCode::CONFLICT,
                "input_line_busy",
                false,
                Some(ApiErrorCode::InputLineBusy),
            ),
            (
                StatusCode::CONFLICT,
                "session_archived",
                false,
                Some(ApiErrorCode::SessionArchived),
            ),
            (
                StatusCode::CONFLICT,
                "session_trashed",
                false,
                Some(ApiErrorCode::SessionTrashed),
            ),
            (
                StatusCode::CONFLICT,
                "diff_base_superseded",
                false,
                Some(ApiErrorCode::DiffBaseSuperseded),
            ),
            (StatusCode::FORBIDDEN, "session_archived", false, None),
            (
                StatusCode::CONFLICT,
                "launch_indeterminate",
                false,
                Some(ApiErrorCode::LaunchIndeterminate),
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "launch_indeterminate",
                false,
                None,
            ),
            (
                StatusCode::CONFLICT,
                "managed_resume_refused",
                false,
                Some(ApiErrorCode::ManagedResumeRefused(
                    ManagedResumeCause::ExecutionContextUnattested,
                )),
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "managed_resume_refused",
                false,
                None,
            ),
            (
                StatusCode::BAD_REQUEST,
                "create_hook_failed",
                false,
                Some(ApiErrorCode::CreateHookFailed),
            ),
            (
                StatusCode::BAD_REQUEST,
                "working_dir_missing",
                false,
                Some(ApiErrorCode::WorkingDirMissing),
            ),
            (
                StatusCode::BAD_REQUEST,
                "branch_not_found",
                false,
                Some(ApiErrorCode::BranchNotFound),
            ),
            (StatusCode::CONFLICT, "branch_not_found", false, None),
            (
                StatusCode::BAD_REQUEST,
                "unknown_image",
                false,
                Some(ApiErrorCode::UnknownImage),
            ),
            (StatusCode::NOT_FOUND, "unknown_image", false, None),
            (
                StatusCode::CONFLICT,
                "group_not_empty",
                false,
                Some(ApiErrorCode::GroupNotEmpty),
            ),
            (StatusCode::FORBIDDEN, "group_not_empty", false, None),
            (
                StatusCode::BAD_GATEWAY,
                "preview_failed",
                false,
                Some(ApiErrorCode::PluginPreviewFailed),
            ),
            (StatusCode::CONFLICT, "preview_failed", false, None),
            (
                StatusCode::BAD_GATEWAY,
                "plugin_reserved_namespace",
                false,
                Some(ApiErrorCode::PluginReservedNamespace),
            ),
            (
                StatusCode::BAD_GATEWAY,
                "plugin_version_unpinned",
                false,
                Some(ApiErrorCode::PluginVersionUnpinned),
            ),
            (
                StatusCode::BAD_GATEWAY,
                "plugin_tree_hash_mismatch",
                false,
                Some(ApiErrorCode::PluginTreeHashMismatch),
            ),
            (StatusCode::CONFLICT, "plugin_version_unpinned", false, None),
            (
                StatusCode::CONFLICT,
                "plugin_job_active",
                false,
                Some(ApiErrorCode::PluginJobActive),
            ),
            (StatusCode::BAD_GATEWAY, "plugin_job_active", false, None),
            (
                StatusCode::CONFLICT,
                "account_swap_unavailable",
                false,
                Some(ApiErrorCode::AccountSwapUnavailable),
            ),
            (
                StatusCode::CONFLICT,
                "worktree_restore_failed",
                false,
                Some(ApiErrorCode::WorktreeRestoreFailed),
            ),
            (
                StatusCode::CONFLICT,
                "host_only_agent_in_sandbox",
                false,
                Some(ApiErrorCode::HostOnlyAgentInSandbox),
            ),
            (
                StatusCode::CONFLICT,
                "host_only_agent_worker_stopped",
                false,
                Some(ApiErrorCode::HostOnlyAgentWorkerStopped),
            ),
            (
                StatusCode::CONFLICT,
                "model_pinned",
                false,
                Some(ApiErrorCode::ModelPinned),
            ),
            (StatusCode::BAD_REQUEST, "model_pinned", false, None),
            (
                StatusCode::CONFLICT,
                "pull_replaced",
                false,
                Some(ApiErrorCode::PullReplaced),
            ),
            (StatusCode::BAD_REQUEST, "pull_replaced", false, None),
            (
                StatusCode::FORBIDDEN,
                "pull_disabled",
                false,
                Some(ApiErrorCode::PullDisabled),
            ),
            (StatusCode::CONFLICT, "pull_disabled", false, None),
            (
                StatusCode::BAD_REQUEST,
                "unknown_agent",
                false,
                Some(ApiErrorCode::UnknownAgent),
            ),
            (StatusCode::CONFLICT, "unknown_agent", false, None),
            (
                StatusCode::BAD_REQUEST,
                "invalid_snooze_duration",
                false,
                Some(ApiErrorCode::InvalidSnoozeDuration),
            ),
            (StatusCode::CONFLICT, "invalid_snooze_duration", false, None),
            (
                StatusCode::NOT_FOUND,
                "session_not_found",
                false,
                Some(ApiErrorCode::SessionNotFound),
            ),
            (
                StatusCode::NOT_FOUND,
                "project_not_found",
                false,
                Some(ApiErrorCode::ProjectNotFound),
            ),
            (
                StatusCode::NOT_FOUND,
                "profile_not_found",
                false,
                Some(ApiErrorCode::ProfileNotFound),
            ),
            (StatusCode::BAD_REQUEST, "profile_not_found", false, None),
            (
                StatusCode::BAD_REQUEST,
                "invalid_mcp_toggle_key",
                false,
                Some(ApiErrorCode::InvalidMcpToggleKey),
            ),
            (StatusCode::NOT_FOUND, "invalid_mcp_toggle_key", false, None),
            (
                StatusCode::NOT_FOUND,
                "mcp_server_not_found",
                false,
                Some(ApiErrorCode::McpServerNotFound),
            ),
            (
                StatusCode::BAD_REQUEST,
                "mcp_server_unsupported",
                false,
                Some(ApiErrorCode::McpServerUnsupported),
            ),
            (
                StatusCode::BAD_REQUEST,
                "mcp_server_not_owned",
                false,
                Some(ApiErrorCode::McpServerNotOwned),
            ),
            (
                StatusCode::BAD_REQUEST,
                "mcp_project_required",
                false,
                Some(ApiErrorCode::McpProjectRequired),
            ),
            (
                StatusCode::NOT_FOUND,
                "mcp_login_not_found",
                false,
                Some(ApiErrorCode::McpLoginNotFound),
            ),
            (
                StatusCode::CONFLICT,
                "mcp_server_no_login_needed",
                false,
                Some(ApiErrorCode::McpServerNoLoginNeeded),
            ),
            (
                StatusCode::GONE,
                "mcp_login_expired",
                false,
                Some(ApiErrorCode::McpLoginExpired),
            ),
            (
                StatusCode::BAD_REQUEST,
                "mcp_login_invalid",
                false,
                Some(ApiErrorCode::McpLoginInvalid),
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "mcp_login_rate_limited",
                false,
                Some(ApiErrorCode::McpLoginRateLimited),
            ),
            (
                StatusCode::BAD_GATEWAY,
                "mcp_auth_failed",
                false,
                Some(ApiErrorCode::McpAuthFailed),
            ),
            (StatusCode::CONFLICT, "mcp_auth_failed", false, None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ERROR_CODE_HEADER, HeaderValue::from_static(value));
            assert_eq!(
                ApiErrorCode::from_headers(status, &headers, resolving),
                expected
            );
            headers.append(ERROR_CODE_HEADER, HeaderValue::from_static(value));
            assert_eq!(
                ApiErrorCode::from_headers(status, &headers, resolving),
                None
            );
        }
    }

    #[test]
    fn every_terminal_switch_reason_decodes_only_with_its_status() {
        use serde::Deserialize;
        use TerminalSwitchReason::*;
        // Every variant in declaration order, from the derived Deserialize, so `ALL` can't drop one.
        let variants: Vec<_> = (0..)
            .map_while(|index| {
                TerminalSwitchReason::deserialize(serde::de::value::U32Deserializer::<
                    serde::de::value::Error,
                >::new(index))
                .ok()
            })
            .collect();
        assert_eq!(variants, TerminalSwitchReason::ALL);
        for reason in variants {
            let (wire, status) = match reason {
                AgentNotResumable => ("agent_not_resumable", StatusCode::CONFLICT),
                NoConversationYet => ("no_conversation_yet", StatusCode::CONFLICT),
                EarlierConversation => ("earlier_conversation", StatusCode::CONFLICT),
                ConversationNotBound => ("conversation_not_bound", StatusCode::CONFLICT),
                Sandboxed => ("sandboxed", StatusCode::CONFLICT),
                HandoffPending => ("handoff_pending", StatusCode::SERVICE_UNAVAILABLE),
                NoTerminalTool => ("no_terminal_tool", StatusCode::CONFLICT),
                ContextUnconfirmed => ("context_unconfirmed", StatusCode::SERVICE_UNAVAILABLE),
                SessionChanged => ("session_changed", StatusCode::CONFLICT),
                PlanChanged => ("plan_changed", StatusCode::CONFLICT),
                NotStructured => ("not_structured", StatusCode::CONFLICT),
                CommandSelectsConversation => {
                    ("command_selects_conversation", StatusCode::CONFLICT)
                }
                CommandSelectorConflict => ("command_selector_conflict", StatusCode::CONFLICT),
                SandboxStartFailed => ("sandbox_start_failed", StatusCode::CONFLICT),
                ResumeUnverifiable => ("resume_unverifiable", StatusCode::CONFLICT),
            };
            assert_eq!(reason.as_str(), wire);
            let code = ApiErrorCode::TerminalSwitchRefused(reason);
            let mut headers = HeaderMap::new();
            headers.insert(ERROR_CODE_HEADER, HeaderValue::from_static(wire));
            assert_eq!(
                ApiErrorCode::from_headers(status, &headers, false),
                Some(code),
                "{wire}"
            );
            let other = if status == StatusCode::CONFLICT {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            };
            assert_eq!(
                ApiErrorCode::from_headers(other, &headers, false),
                None,
                "{wire}"
            );
        }
    }

    #[test]
    fn managed_resume_cause_headers_cannot_expand_or_erase_a_refusal() {
        use ManagedResumeCause::*;
        for (value, expected) in [
            ("wrapper_contract_required", WrapperContractRequired),
            ("unsupported_managed_arguments", UnsupportedManagedArguments),
            ("opencode_schema_unattested", OpenCodeSchemaUnattested),
            (
                "pi_transcript_binding_required",
                PiTranscriptBindingRequired,
            ),
            (
                "omp_transcript_binding_required",
                OmpTranscriptBindingRequired,
            ),
            ("pi_pinned_fork_unsupported", PiPinnedForkUnsupported),
            ("codex_conversation_unverified", CodexConversationUnverified),
            ("execution_context_unattested", ExecutionContextUnattested),
            ("secret-token", ExecutionContextUnattested),
            (
                "wrapper_contract_required, secret-token",
                ExecutionContextUnattested,
            ),
            (
                "omp_transcript_binding_required, execution_context_unattested",
                ExecutionContextUnattested,
            ),
            (
                "pi_transcript_binding_required, execution_context_unattested",
                ExecutionContextUnattested,
            ),
            ("", ExecutionContextUnattested),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(MANAGED_RESUME_CAUSE_HEADER, HeaderValue::from_static(value));
            assert_eq!(
                ApiErrorCode::from_headers(StatusCode::CONFLICT, &headers, false),
                None
            );
            headers.insert(
                ERROR_CODE_HEADER,
                HeaderValue::from_static("managed_resume_refused"),
            );
            assert_eq!(
                ApiErrorCode::from_headers(StatusCode::CONFLICT, &headers, false),
                Some(ApiErrorCode::ManagedResumeRefused(expected)),
            );
            assert_eq!(
                ApiErrorCode::from_headers(StatusCode::BAD_REQUEST, &headers, false),
                None
            );
            headers.append(MANAGED_RESUME_CAUSE_HEADER, HeaderValue::from_static(value));
            assert_eq!(
                ApiErrorCode::from_headers(StatusCode::CONFLICT, &headers, false),
                Some(ApiErrorCode::ManagedResumeRefused(
                    ExecutionContextUnattested
                )),
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            ERROR_CODE_HEADER,
            HeaderValue::from_static("managed_resume_refused"),
        );
        headers.insert(
            MANAGED_RESUME_CAUSE_HEADER,
            HeaderValue::from_bytes(b"\xff").unwrap(),
        );
        assert_eq!(
            ApiErrorCode::from_headers(StatusCode::CONFLICT, &headers, false),
            Some(ApiErrorCode::ManagedResumeRefused(
                ExecutionContextUnattested
            )),
        );
    }

    /// Every code; the count is checked against the enum declaration.
    fn all_codes() -> Vec<ApiErrorCode> {
        use ApiErrorCode::*;
        let mut all = vec![
            ReadOnly,
            ElevationRequired,
            AccessPolicyDenied,
            CityhallMode,
            LocalPluginSourceRequired,
            PluginPreviewFailed,
            PluginReservedNamespace,
            PluginVersionUnpinned,
            PluginTreeHashMismatch,
            PluginJobActive,
            PluginAlreadyInstalled,
            AgentExtensionRefused,
            AgentExtensionBusy,
            LifecycleLocked,
            TrashIncomplete,
            LifecycleSuperseded,
            StaleTarget,
            ProfileMismatch,
            PendingTargetGone,
            StartFailed,
            SandboxLoginRequired,
            SandboxLoginUnsupported,
            BeforeStartHookFailed,
            SandboxMigrationDeferred,
            SandboxMigrationFailed,
            PurgeFailed,
            TlsRequired,
            ProtocolMismatch,
            RuntimeEpochMismatch,
            ResumeFailed,
            WorkerNotReady,
            ManagedResumeRefused(ManagedResumeCause::ExecutionContextUnattested),
            LaunchIndeterminate,
            NoRevive,
            CreationTrustChanged,
            CreationCancelled,
            CreationNotPending,
            CreateHookFailed,
            CreateOutcomeUnknown,
            PinSelectionRefused,
            PinNamespaceBusy,
            OutcomeUnconfirmed,
            QueueClearNotSaved,
            WorkingDirMissing,
            BranchNotFound,
            UnknownImage,
            AgentHooksNotApproved,
            SmartRenameSkipped,
            SmartRenameFailed,
            SmartRenameTimeout,
            GroupNotEmpty,
            GroupSessionsRequired,
            SessionNotRunning,
            InputLineBusy,
            AgentBlocked,
            SessionArchived,
            SessionTrashed,
            DiffBaseSuperseded,
            SetBaseRepoRefused,
            SetBaseSelectionRefused,
            AccountSwapUnavailable,
            ModelPinned,
            UnknownAgent,
            ProviderPluginInactive,
            ProviderCallUndeclared,
            ProviderRequestTooLarge,
            ProviderResponseTooLarge,
            ProviderNoWorker,
            ProviderWorkerGone,
            ProviderTimeout,
            ProviderSuperseded,
            ProviderMethodNotFound,
            ProviderRejected,
            ProviderQueueFull,
            WorktreeRestoreFailed,
            SessionRunning,
            DuplicateSession,
            WorktreeTied,
            WorktreeNotManaged,
            WorktreeNameUnchanged,
            WorktreeEditConflict,
            HostOnlyAgentInSandbox,
            HostOnlyAgentWorkerStopped,
            PullReplaced,
            PullDisabled,
            InvalidSnoozeDuration,
            SessionNotFound,
            ProjectNotFound,
            ProfileNotFound,
            InvalidMcpToggleKey,
            McpServerUnsupported,
            McpServerNotOwned,
            McpServerNotFound,
            McpProjectRequired,
            McpLoginInvalid,
            McpLoginNotFound,
            McpLoginExpired,
            McpLoginRateLimited,
            McpAuthFailed,
            McpServerNoLoginNeeded,
        ];
        all.extend(TerminalSwitchReason::ALL.map(TerminalSwitchRefused));
        let source = include_str!("error.rs");
        let body = &source[source.find("pub enum ApiErrorCode {").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let declared = body
            .lines()
            .filter(|line| {
                let Some(rest) = line.strip_prefix("    ") else {
                    return false;
                };
                let name = rest.trim_start_matches(char::is_alphanumeric);
                rest.starts_with(char::is_uppercase)
                    && matches!(name.chars().next(), Some(',' | '(' | ' '))
            })
            .count();
        // TerminalSwitchRefused is one declared variant carrying every reason.
        assert_eq!(all.len() - TerminalSwitchReason::ALL.len() + 1, declared);
        all
    }

    #[test]
    fn every_error_code_round_trips_through_its_header_and_status() {
        let all = all_codes();
        let mut seen = std::collections::HashSet::new();
        for code in all {
            assert!(seen.insert(code.as_str()), "duplicate {}", code.as_str());
            let mut headers = HeaderMap::new();
            headers.insert(ERROR_CODE_HEADER, HeaderValue::from_static(code.as_str()));
            assert_eq!(
                ApiErrorCode::from_headers(code.status(), &headers, true),
                Some(code),
                "{}",
                code.as_str()
            );
            let wrong = if code.status() == StatusCode::IM_A_TEAPOT {
                StatusCode::OK
            } else {
                StatusCode::IM_A_TEAPOT
            };
            assert_eq!(
                ApiErrorCode::from_headers(wrong, &headers, true),
                None,
                "{}",
                code.as_str()
            );
        }
    }
}
