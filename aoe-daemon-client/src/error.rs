//! Fixed error discriminators shared by native clients and daemon handlers.

use reqwest::{
    header::{HeaderMap, HeaderValue},
    StatusCode,
};
use serde::{Deserialize, Serialize};

pub const ERROR_CODE_HEADER: &str = "aoe-error-code";
pub const MANAGED_RESUME_CAUSE_HEADER: &str = "aoe-managed-resume-cause";
pub const MANAGED_RESUME_ARGUMENT_HEADER: &str = "aoe-managed-resume-argument";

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
    /// A plugin command's end was not proven, so plugin changes are fenced.
    PluginRecoveryRequired,
    PluginJobActive,
    PluginAlreadyInstalled,
    PluginInactive,
    /// No installed plugin declares the page or its terminal view.
    PluginTerminalNotFound,
    PluginTerminalFailed,
    /// The page takes no links, or not this one.
    PluginLinkInvalid,
    /// No running worker for a plugin command's plugin.
    NoWorker,
    /// No active plugin command matches the requested id.
    UnknownCommand,
    PluginCliUnsupported,
    PluginCliContext,
    PluginCliArguments,
    PluginCliReply,
    PluginCliTimeout,
    PluginCliAdmissionTimeout,
    PluginCliWorkerGone,
    /// The target session does not exist.
    UnknownSession,
    /// The plugin host is not running.
    NoHost,
    /// Only the Daemon's owner on its Unix socket may ask for this.
    LocalOwnerRequired,
    /// A companion extension decision named a changed plugin, or a target AoE did not install.
    AgentExtensionRefused,
    /// Another plugin operation holds the operation lock.
    AgentExtensionBusy,
    /// Terminal attach could not read canonical state before selecting a Session.
    AttachSelectionBusy,
    LifecycleLocked,
    TrashIncomplete,
    LifecycleSuperseded,
    /// A conditional mutation no longer identifies its selected target.
    StaleTarget,
    /// Recovery admission refused Retry before sending input.
    RecoveryRetryRefused,
    /// A Group move's Sessions are not the ones the client named, or changed before it committed.
    GroupMembershipChanged,
    /// An exact ACP stop committed but the Worker retirement is not yet proven.
    AcpWorkerRetirementPending,
    /// The caller selected its target under a profile the Daemon does not serve.
    ProfileMismatch,
    PendingTargetGone,
    /// An approval the Daemon still holds could not take that answer.
    ApprovalRefused,
    /// The Daemon could not read the plugin's report, so nothing was written.
    ApprovalUnverifiable,
    /// The decision is recorded and written to the plugin, but the pane was not woken, so
    /// the agent may still be waiting. Repeating the same decision retries the wake.
    ApprovalWakeFailed,
    TlsRequired,
    /// A native client did not name the Daemon's runtime protocol version.
    ProtocolMismatch,
    RuntimeEpochMismatch,
    /// A stop or superseding launch cancelled a structured worker start.
    SpawnCancelled,
    /// Another caller already owns this structured worker restart.
    RestartInProgress,
    ResumeFailed,
    ResumeTargetRefused,
    ImportRefused,
    /// A structured session's worker did not come up, or was lost.
    WorkerNotReady,
    /// The agent connection could not accept an ACP request.
    AcpConnectionUnavailable,
    /// The Daemon could not read the current control state safely.
    AcpControlStateUnavailable,
    LaunchIndeterminate,
    RestoredShellCollision,
    ManagedResumeRefused(ManagedResumeCause),
    StartFailed,
    SandboxLoginRequired,
    SandboxLoginUnsupported,
    /// AoE left the Session's sandbox container alone, or could not set it up.
    SandboxRefused,
    /// A tool switch was refused before anything changed, because it would remove a sandbox
    /// container that holds, or may hold, the only copy of the conversation.
    ToolSwitchRefused,
    /// `sandbox.required` is on and the Session would run on the host.
    SandboxRequired,
    /// The global config, which may hold `sandbox.required`, cannot be read, and the Session
    /// would run on the host.
    SandboxConfigUnreadable,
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
    CleanupInventoryUnavailable,
    MaintenanceUnavailable,
    CleanupPlanCapacity,
    RenameNotApplied,
    QueueClearNotSaved,
    /// The Client withdrew this queue removal (`POST .../queue/{promptId}/keep`) before it ran.
    QueueRemovalWithdrawn,
    /// The project path is not a directory on the Daemon host.
    WorkingDirMissing,
    /// A worktree checkout named a branch that exists neither locally nor on a remote.
    BranchNotFound,
    AttachBranchExists,
    AttachResumeBound,
    AttachProjectRefused,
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
    RenameBranchExists,
    RenameBranchShared,
    RenameBranchInvalid,
    RenameBranchProtected,
    RenameBranchNotManaged,
    RenameBranchNotTied,
    /// A person's unsent text is in the terminal agent's input box.
    InputLineBusy,
    /// A declared input-line rule could not read the terminal agent's input box.
    InputLineUnreadable,
    /// The terminal agent is showing a dialog of its own instead of accepting input.
    AgentBlocked,
    /// Claude Code is asking whether to trust the Session's folder.
    AgentFolderNotTrusted,
    /// The same question although pre-trust was in effect.
    AgentFolderTrustRefused,
    /// Claude Code is asking to accept Bypass Permissions mode.
    AgentBypassNotAccepted,
    /// The agent is waiting on a dialog or question its status rules recognize.
    AgentWaiting,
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
    /// The requested agent cannot run: its featured plugin is not installed, or
    /// `aoe serve --remote` holds its dev plugin.
    AgentUnavailable,
    /// The configured default agent names no agent the Daemon can launch.
    DefaultAgentUnresolved,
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
    AmbiguousSession,
    /// The runtime serves no such surface (for example, a keys write to a worker's terminal).
    SurfaceUnavailable,
    ProjectNotFound,
    ProfileNotFound,
    InvalidMcpToggleKey,
    McpServerNotFound,
    McpServerExists,
    McpChoiceNotRecorded,
    McpServerUnsupported,
    McpServerNotOwned,
    McpServerNoLoginNeeded,
    McpProjectRequired,
    McpLoginNotFound,
    McpLoginExpired,
    McpLoginInvalid,
    McpLoginRateLimited,
    McpAuthFailed,
    ReplacedBinaryRejected,
    ReportChanged,
    DaemonRestartUnavailable,
    DaemonRestartFailed,
    SpeechNotConfigured,
    /// Not an address, or one that would carry a key over the internet without TLS.
    SpeechAddressRefused,
    SpeechSignInRefused,
    SpeechUnreachable,
    /// The Speech server answered, but not with a transcript.
    SpeechFailed,
    /// The connection was replaced or forgotten while a new one was being tested.
    SpeechChanged,
    SpeechBusy,
    /// Voice sessions are off by default; user must enable them first.
    VoiceDisabled,
    /// No API key configured for the voice provider.
    VoiceNotConfigured,
    /// A voice session already exists for this profile.
    VoiceBusy,
    /// No voice session with this id for this profile.
    VoiceSessionNotFound,
    /// The provider rejected the API key.
    VoiceSignInRefused,
    /// The provider is unreachable.
    VoiceUnreachable,
    /// The provider answered, but not in the expected shape.
    VoiceFailed,
    /// The stored voice connection was replaced meanwhile.
    VoiceChanged,
    /// SDP exchange with the provider failed.
    VoiceSdpExchangeFailed,
    /// Tool calls are not enabled yet.
    VoiceToolDenied,
    /// Tool call timed out.
    VoiceToolTimeout,
    /// Tool call requires user confirmation before proceeding.
    VoiceToolConfirmationRequired,
    /// Tool call exceeded rate limits.
    VoiceToolRateLimited,
    /// Adding a device needs a passphrase, so each one has its own sign-in.
    DeviceCodeNeedsPassphrase,
    /// No address another device can open.
    DeviceCodeUnreachable,
    /// The code is wrong, used, closed or too old; which one is not said.
    DeviceCodeEnded,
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
            Self::PluginRecoveryRequired => "plugin_recovery_required",
            Self::PluginJobActive => "plugin_job_active",
            Self::PluginAlreadyInstalled => "plugin_already_installed",
            Self::PluginInactive => "plugin_inactive",
            Self::PluginTerminalNotFound => "plugin_terminal_not_found",
            Self::PluginTerminalFailed => "terminal_failed",
            Self::PluginLinkInvalid => "invalid_link",
            Self::NoWorker => "no_worker",
            Self::UnknownCommand => "unknown_command",
            Self::PluginCliUnsupported => "plugin_cli_unsupported",
            Self::PluginCliContext => "plugin_cli_context",
            Self::PluginCliArguments => "plugin_cli_arguments",
            Self::PluginCliReply => "plugin_cli_reply",
            Self::PluginCliTimeout => "plugin_cli_timeout",
            Self::PluginCliAdmissionTimeout => "plugin_cli_admission_timeout",
            Self::PluginCliWorkerGone => "plugin_cli_worker_gone",
            Self::UnknownSession => "unknown_session",
            Self::NoHost => "no_host",
            Self::LocalOwnerRequired => "local_owner_required",
            Self::AgentExtensionRefused => "agent_extension_refused",
            Self::AgentExtensionBusy => "agent_extension_busy",
            Self::AttachSelectionBusy => "attach_selection_busy",
            Self::LifecycleLocked => "lifecycle_locked",
            Self::TrashIncomplete => "trash_incomplete",
            Self::LifecycleSuperseded => "lifecycle_superseded",
            Self::StaleTarget => "stale_target",
            Self::RecoveryRetryRefused => "recovery_retry_refused",
            Self::GroupMembershipChanged => "group_membership_changed",
            Self::AcpWorkerRetirementPending => "acp_worker_retirement_pending",
            Self::ProfileMismatch => "profile_mismatch",
            Self::PendingTargetGone => "pending_target_gone",
            Self::ApprovalRefused => "approval_refused",
            Self::ApprovalUnverifiable => "approval_unverifiable",
            Self::ApprovalWakeFailed => "approval_wake_failed",
            Self::StartFailed => "start_failed",
            Self::SandboxMigrationDeferred => "sandbox_migration_deferred",
            Self::SandboxMigrationFailed => "sandbox_migration_failed",
            Self::PurgeFailed => "purge_failed",
            Self::TlsRequired => "tls_required",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::RuntimeEpochMismatch => "runtime_epoch_mismatch",
            Self::SpawnCancelled => "spawn_cancelled",
            Self::RestartInProgress => "restart_in_progress",
            Self::ResumeFailed => "resume_failed",
            Self::ResumeTargetRefused => "resume_target_refused",
            Self::ImportRefused => "import_refused",
            Self::WorkerNotReady => "worker_not_ready",
            Self::AcpConnectionUnavailable => "acp_connection_unavailable",
            Self::AcpControlStateUnavailable => "control_state_unavailable",
            Self::LaunchIndeterminate => "launch_indeterminate",
            Self::RestoredShellCollision => "restored_shell_collision",
            Self::ManagedResumeRefused(_) => "managed_resume_refused",
            Self::SandboxLoginRequired => "sandbox_login_required",
            Self::SandboxLoginUnsupported => "sandbox_login_unsupported",
            Self::SandboxRefused => "sandbox_refused",
            Self::ToolSwitchRefused => "tool_switch_refused",
            Self::SandboxRequired => "sandbox_required",
            Self::SandboxConfigUnreadable => "sandbox_config_unreadable",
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
            Self::CleanupInventoryUnavailable => "cleanup_inventory_unavailable",
            Self::MaintenanceUnavailable => "maintenance_unavailable",
            Self::CleanupPlanCapacity => "cleanup_plan_capacity",
            Self::RenameNotApplied => "rename_not_applied",
            Self::QueueClearNotSaved => "queue_clear_not_saved",
            Self::QueueRemovalWithdrawn => "queue_removal_withdrawn",
            Self::WorkingDirMissing => "working_dir_missing",
            Self::BranchNotFound => "branch_not_found",
            Self::AttachBranchExists => "attach_branch_exists",
            Self::AttachResumeBound => "attach_resume_bound",
            Self::AttachProjectRefused => "attach_project_refused",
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
            Self::RenameBranchExists => "rename_branch_exists",
            Self::RenameBranchShared => "rename_branch_shared",
            Self::RenameBranchInvalid => "rename_branch_invalid",
            Self::RenameBranchProtected => "rename_branch_protected",
            Self::RenameBranchNotManaged => "rename_branch_not_managed",
            Self::RenameBranchNotTied => "rename_branch_not_tied",
            Self::InputLineBusy => "input_line_busy",
            Self::InputLineUnreadable => "input_line_unreadable",
            Self::AgentBlocked => "agent_blocked",
            Self::AgentFolderNotTrusted => "agent_folder_not_trusted",
            Self::AgentFolderTrustRefused => "agent_folder_trust_refused",
            Self::AgentBypassNotAccepted => "agent_bypass_not_accepted",
            Self::AgentWaiting => "agent_waiting",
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
            Self::AgentUnavailable => "agent_unavailable",
            Self::DefaultAgentUnresolved => "default_agent_unresolved",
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
            Self::AmbiguousSession => "ambiguous_session",
            Self::SurfaceUnavailable => "surface_unavailable",
            Self::ProjectNotFound => "project_not_found",
            Self::ProfileNotFound => "profile_not_found",
            Self::InvalidMcpToggleKey => "invalid_mcp_toggle_key",
            Self::McpServerNotFound => "mcp_server_not_found",
            Self::McpServerExists => "mcp_server_exists",
            Self::McpChoiceNotRecorded => "mcp_choice_not_recorded",
            Self::McpServerUnsupported => "mcp_server_unsupported",
            Self::McpServerNotOwned => "mcp_server_not_owned",
            Self::McpServerNoLoginNeeded => "mcp_server_no_login_needed",
            Self::McpProjectRequired => "mcp_project_required",
            Self::McpLoginNotFound => "mcp_login_not_found",
            Self::McpLoginExpired => "mcp_login_expired",
            Self::McpLoginInvalid => "mcp_login_invalid",
            Self::McpLoginRateLimited => "mcp_login_rate_limited",
            Self::McpAuthFailed => "mcp_auth_failed",
            Self::ReplacedBinaryRejected => "replaced_binary_rejected",
            Self::ReportChanged => "report_changed",
            Self::DaemonRestartUnavailable => "daemon_restart_unavailable",
            Self::DaemonRestartFailed => "daemon_restart_failed",
            Self::SpeechNotConfigured => "speech_not_configured",
            Self::SpeechAddressRefused => "speech_address_refused",
            Self::SpeechSignInRefused => "speech_sign_in_refused",
            Self::SpeechUnreachable => "speech_unreachable",
            Self::SpeechFailed => "speech_failed",
            Self::SpeechChanged => "speech_changed",
            Self::SpeechBusy => "speech_busy",
            Self::VoiceDisabled => "voice_disabled",
            Self::VoiceNotConfigured => "voice_not_configured",
            Self::VoiceBusy => "voice_busy",
            Self::VoiceSessionNotFound => "voice_session_not_found",
            Self::VoiceSignInRefused => "voice_sign_in_refused",
            Self::VoiceUnreachable => "voice_unreachable",
            Self::VoiceFailed => "voice_failed",
            Self::VoiceChanged => "voice_changed",
            Self::VoiceSdpExchangeFailed => "voice_sdp_exchange_failed",
            Self::VoiceToolDenied => "voice_tool_denied",
            Self::VoiceToolTimeout => "voice_tool_timeout",
            Self::VoiceToolConfirmationRequired => "voice_tool_confirmation_required",
            Self::VoiceToolRateLimited => "voice_tool_rate_limited",
            Self::DeviceCodeNeedsPassphrase => "device_code_needs_passphrase",
            Self::DeviceCodeUnreachable => "device_code_unreachable",
            Self::DeviceCodeEnded => "device_code_ended",
            Self::TerminalSwitchRefused(reason) => reason.as_str(),
        }
    }

    pub const fn status(self) -> StatusCode {
        match self {
            Self::ReadOnly
            | Self::ElevationRequired
            | Self::AccessPolicyDenied
            | Self::LocalPluginSourceRequired
            | Self::LocalOwnerRequired
            | Self::CityhallMode
            | Self::PullDisabled => StatusCode::FORBIDDEN,
            Self::AttachSelectionBusy
            | Self::LifecycleLocked
            | Self::TrashIncomplete
            | Self::LifecycleSuperseded
            | Self::StaleTarget
            | Self::RecoveryRetryRefused
            | Self::GroupMembershipChanged
            | Self::AcpWorkerRetirementPending
            | Self::ProfileMismatch
            | Self::RuntimeEpochMismatch
            | Self::PinNamespaceBusy
            | Self::SpawnCancelled
            | Self::RestartInProgress
            | Self::ResumeFailed
            | Self::AcpConnectionUnavailable
            | Self::LaunchIndeterminate
            | Self::RestoredShellCollision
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
            | Self::PluginInactive
            | Self::AgentExtensionRefused
            | Self::AgentExtensionBusy
            | Self::GroupNotEmpty
            | Self::SessionNotRunning
            | Self::SessionRunning
            | Self::DuplicateSession
            | Self::WorktreeTied
            | Self::WorktreeEditConflict
            | Self::RenameBranchExists
            | Self::RenameBranchShared
            | Self::RenameBranchProtected
            | Self::InputLineBusy
            | Self::InputLineUnreadable
            | Self::AgentBlocked
            | Self::AgentFolderNotTrusted
            | Self::AgentFolderTrustRefused
            | Self::AgentBypassNotAccepted
            | Self::AgentWaiting
            | Self::SessionArchived
            | Self::SessionTrashed
            | Self::DiffBaseSuperseded
            | Self::AccountSwapUnavailable
            | Self::HostOnlyAgentInSandbox
            | Self::HostOnlyAgentWorkerStopped
            | Self::ModelPinned
            | Self::PullReplaced
            | Self::ReplacedBinaryRejected
            | Self::ReportChanged
            | Self::DaemonRestartUnavailable
            | Self::SpeechNotConfigured
            | Self::DeviceCodeNeedsPassphrase
            | Self::DeviceCodeUnreachable
            | Self::SpeechChanged
            | Self::SandboxLoginRequired
            | Self::SandboxLoginUnsupported
            | Self::SandboxRefused
            | Self::ToolSwitchRefused
            | Self::SandboxRequired
            | Self::SandboxConfigUnreadable
            | Self::AttachBranchExists
            | Self::AttachResumeBound
            | Self::QueueRemovalWithdrawn
            | Self::WorktreeRestoreFailed => StatusCode::CONFLICT,
            Self::PluginTerminalFailed => StatusCode::INTERNAL_SERVER_ERROR,
            Self::PendingTargetGone => StatusCode::NOT_FOUND,
            Self::ApprovalRefused => StatusCode::CONFLICT,
            Self::ApprovalUnverifiable | Self::ApprovalWakeFailed => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::ProviderPluginInactive | Self::ProviderCallUndeclared => StatusCode::NOT_FOUND,
            Self::ProviderRequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::ProviderResponseTooLarge
            | Self::ProviderWorkerGone
            | Self::ProviderMethodNotFound
            | Self::ProviderRejected => StatusCode::BAD_GATEWAY,
            Self::ProviderNoWorker | Self::ProviderQueueFull | Self::NoHost => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::ProviderTimeout | Self::PluginCliTimeout | Self::PluginCliAdmissionTimeout => {
                StatusCode::GATEWAY_TIMEOUT
            }
            Self::PluginCliUnsupported | Self::PluginCliContext => StatusCode::BAD_REQUEST,
            Self::PluginCliArguments => StatusCode::PAYLOAD_TOO_LARGE,
            Self::PluginCliReply | Self::PluginCliWorkerGone => StatusCode::BAD_GATEWAY,
            Self::ProviderSuperseded => StatusCode::CONFLICT,
            Self::TlsRequired | Self::ProtocolMismatch => StatusCode::UPGRADE_REQUIRED,
            Self::CreateHookFailed
            | Self::ResumeTargetRefused
            | Self::ImportRefused
            | Self::WorkingDirMissing
            | Self::BranchNotFound
            | Self::AttachProjectRefused
            | Self::UnknownImage
            | Self::WorktreeNotManaged
            | Self::RenameBranchInvalid
            | Self::RenameBranchNotManaged
            | Self::RenameBranchNotTied
            | Self::WorktreeNameUnchanged
            | Self::SetBaseRepoRefused
            | Self::GroupSessionsRequired
            | Self::UnknownAgent
            | Self::AgentUnavailable
            | Self::DefaultAgentUnresolved
            | Self::InvalidSnoozeDuration
            | Self::InvalidMcpToggleKey
            | Self::McpServerUnsupported
            | Self::McpServerNotOwned
            | Self::McpProjectRequired
            | Self::McpLoginInvalid
            | Self::PluginLinkInvalid
            | Self::SpeechAddressRefused
            | Self::VoiceDisabled
            | Self::VoiceNotConfigured
            | Self::VoiceToolDenied
            | Self::VoiceToolConfirmationRequired
            | Self::AmbiguousSession
            | Self::SurfaceUnavailable => StatusCode::BAD_REQUEST,
            Self::SessionNotFound
            | Self::VoiceSessionNotFound
            | Self::ProjectNotFound
            | Self::ProfileNotFound
            | Self::McpServerNotFound
            | Self::McpLoginNotFound
            | Self::DeviceCodeEnded
            | Self::PluginTerminalNotFound
            | Self::NoWorker
            | Self::UnknownCommand
            | Self::UnknownSession => StatusCode::NOT_FOUND,
            Self::McpLoginExpired => StatusCode::GONE,
            Self::McpLoginRateLimited
            | Self::SpeechBusy
            | Self::CleanupPlanCapacity
            | Self::VoiceBusy
            | Self::VoiceToolRateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::SmartRenameSkipped
            | Self::McpServerNoLoginNeeded
            | Self::McpServerExists
            | Self::VoiceChanged => StatusCode::CONFLICT,
            Self::SmartRenameFailed
            | Self::PluginPreviewFailed
            | Self::PluginReservedNamespace
            | Self::PluginVersionUnpinned
            | Self::PluginTreeHashMismatch
            | Self::PluginRecoveryRequired
            | Self::BeforeStartHookFailed
            | Self::McpAuthFailed
            | Self::SpeechSignInRefused
            | Self::SpeechUnreachable
            | Self::SpeechFailed
            | Self::VoiceSignInRefused
            | Self::VoiceUnreachable
            | Self::VoiceFailed
            | Self::VoiceSdpExchangeFailed => StatusCode::BAD_GATEWAY,
            Self::SmartRenameTimeout | Self::VoiceToolTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::StartFailed
            | Self::SandboxMigrationFailed
            | Self::QueueClearNotSaved
            | Self::McpChoiceNotRecorded
            | Self::DaemonRestartFailed => StatusCode::INTERNAL_SERVER_ERROR,
            Self::PinSelectionRefused | Self::SetBaseSelectionRefused => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::OutcomeUnconfirmed
            | Self::CleanupInventoryUnavailable
            | Self::MaintenanceUnavailable
            | Self::RenameNotApplied
            | Self::WorkerNotReady
            | Self::AcpControlStateUnavailable => StatusCode::SERVICE_UNAVAILABLE,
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
            b"plugin_recovery_required" => Self::PluginRecoveryRequired,
            b"plugin_job_active" => Self::PluginJobActive,
            b"plugin_already_installed" => Self::PluginAlreadyInstalled,
            b"plugin_inactive" => Self::PluginInactive,
            b"plugin_terminal_not_found" => Self::PluginTerminalNotFound,
            b"terminal_failed" => Self::PluginTerminalFailed,
            b"invalid_link" => Self::PluginLinkInvalid,
            b"no_worker" => Self::NoWorker,
            b"unknown_command" => Self::UnknownCommand,
            b"plugin_cli_unsupported" => Self::PluginCliUnsupported,
            b"plugin_cli_context" => Self::PluginCliContext,
            b"plugin_cli_arguments" => Self::PluginCliArguments,
            b"plugin_cli_reply" => Self::PluginCliReply,
            b"plugin_cli_timeout" => Self::PluginCliTimeout,
            b"plugin_cli_admission_timeout" => Self::PluginCliAdmissionTimeout,
            b"plugin_cli_worker_gone" => Self::PluginCliWorkerGone,
            b"unknown_session" => Self::UnknownSession,
            b"no_host" => Self::NoHost,
            b"local_owner_required" => Self::LocalOwnerRequired,
            b"agent_extension_refused" => Self::AgentExtensionRefused,
            b"agent_extension_busy" => Self::AgentExtensionBusy,
            b"attach_selection_busy" => Self::AttachSelectionBusy,
            b"lifecycle_locked" => Self::LifecycleLocked,
            b"trash_incomplete" => Self::TrashIncomplete,
            b"lifecycle_superseded" => Self::LifecycleSuperseded,
            b"stale_target" => Self::StaleTarget,
            b"recovery_retry_refused" => Self::RecoveryRetryRefused,
            b"group_membership_changed" => Self::GroupMembershipChanged,
            b"acp_worker_retirement_pending" => Self::AcpWorkerRetirementPending,
            b"profile_mismatch" => Self::ProfileMismatch,
            b"pending_target_gone" if resolving_pending_target => Self::PendingTargetGone,
            b"approval_refused" => Self::ApprovalRefused,
            b"approval_unverifiable" => Self::ApprovalUnverifiable,
            b"approval_wake_failed" => Self::ApprovalWakeFailed,
            b"tls_required" => Self::TlsRequired,
            b"protocol_mismatch" => Self::ProtocolMismatch,
            b"runtime_epoch_mismatch" => Self::RuntimeEpochMismatch,
            b"create_outcome_unknown" => Self::CreateOutcomeUnknown,
            b"pin_selection_refused" => Self::PinSelectionRefused,
            b"pin_namespace_busy" => Self::PinNamespaceBusy,
            b"outcome_unconfirmed" => Self::OutcomeUnconfirmed,
            b"cleanup_inventory_unavailable" => Self::CleanupInventoryUnavailable,
            b"maintenance_unavailable" => Self::MaintenanceUnavailable,
            b"cleanup_plan_capacity" => Self::CleanupPlanCapacity,
            b"rename_not_applied" => Self::RenameNotApplied,
            b"queue_clear_not_saved" => Self::QueueClearNotSaved,
            b"queue_removal_withdrawn" => Self::QueueRemovalWithdrawn,
            b"agent_hooks_not_approved" => Self::AgentHooksNotApproved,
            b"spawn_cancelled" => Self::SpawnCancelled,
            b"restart_in_progress" => Self::RestartInProgress,
            b"resume_failed" => Self::ResumeFailed,
            b"resume_target_refused" => Self::ResumeTargetRefused,
            b"import_refused" => Self::ImportRefused,
            b"worker_not_ready" => Self::WorkerNotReady,
            b"acp_connection_unavailable" => Self::AcpConnectionUnavailable,
            b"control_state_unavailable" => Self::AcpControlStateUnavailable,
            b"launch_indeterminate" => Self::LaunchIndeterminate,
            b"restored_shell_collision" => Self::RestoredShellCollision,
            b"managed_resume_refused" => Self::ManagedResumeRefused(managed_resume_cause(headers)),
            b"no_revive" => Self::NoRevive,
            b"creation_trust_changed" => Self::CreationTrustChanged,
            b"creation_cancelled" => Self::CreationCancelled,
            b"start_failed" => Self::StartFailed,
            b"sandbox_login_required" => Self::SandboxLoginRequired,
            b"sandbox_login_unsupported" => Self::SandboxLoginUnsupported,
            b"sandbox_refused" => Self::SandboxRefused,
            b"tool_switch_refused" => Self::ToolSwitchRefused,
            b"sandbox_required" => Self::SandboxRequired,
            b"sandbox_config_unreadable" => Self::SandboxConfigUnreadable,
            b"before_start_hook_failed" => Self::BeforeStartHookFailed,
            b"sandbox_migration_deferred" => Self::SandboxMigrationDeferred,
            b"sandbox_migration_failed" => Self::SandboxMigrationFailed,
            b"purge_failed" => Self::PurgeFailed,
            b"creation_not_pending" => Self::CreationNotPending,
            b"create_hook_failed" => Self::CreateHookFailed,
            b"working_dir_missing" => Self::WorkingDirMissing,
            b"branch_not_found" => Self::BranchNotFound,
            b"attach_branch_exists" => Self::AttachBranchExists,
            b"attach_resume_bound" => Self::AttachResumeBound,
            b"attach_project_refused" => Self::AttachProjectRefused,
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
            b"rename_branch_exists" => Self::RenameBranchExists,
            b"rename_branch_shared" => Self::RenameBranchShared,
            b"rename_branch_invalid" => Self::RenameBranchInvalid,
            b"rename_branch_protected" => Self::RenameBranchProtected,
            b"rename_branch_not_managed" => Self::RenameBranchNotManaged,
            b"rename_branch_not_tied" => Self::RenameBranchNotTied,
            b"input_line_busy" => Self::InputLineBusy,
            b"input_line_unreadable" => Self::InputLineUnreadable,
            b"agent_blocked" => Self::AgentBlocked,
            b"agent_folder_not_trusted" => Self::AgentFolderNotTrusted,
            b"agent_folder_trust_refused" => Self::AgentFolderTrustRefused,
            b"agent_bypass_not_accepted" => Self::AgentBypassNotAccepted,
            b"agent_waiting" => Self::AgentWaiting,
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
            b"agent_unavailable" => Self::AgentUnavailable,
            b"default_agent_unresolved" => Self::DefaultAgentUnresolved,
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
            b"ambiguous_session" => Self::AmbiguousSession,
            b"surface_unavailable" => Self::SurfaceUnavailable,
            b"project_not_found" => Self::ProjectNotFound,
            b"profile_not_found" => Self::ProfileNotFound,
            b"invalid_mcp_toggle_key" => Self::InvalidMcpToggleKey,
            b"mcp_server_not_found" => Self::McpServerNotFound,
            b"mcp_server_exists" => Self::McpServerExists,
            b"mcp_choice_not_recorded" => Self::McpChoiceNotRecorded,
            b"mcp_server_unsupported" => Self::McpServerUnsupported,
            b"mcp_server_not_owned" => Self::McpServerNotOwned,
            b"mcp_server_no_login_needed" => Self::McpServerNoLoginNeeded,
            b"mcp_project_required" => Self::McpProjectRequired,
            b"mcp_login_not_found" => Self::McpLoginNotFound,
            b"mcp_login_expired" => Self::McpLoginExpired,
            b"mcp_login_invalid" => Self::McpLoginInvalid,
            b"mcp_login_rate_limited" => Self::McpLoginRateLimited,
            b"mcp_auth_failed" => Self::McpAuthFailed,
            b"replaced_binary_rejected" => Self::ReplacedBinaryRejected,
            b"report_changed" => Self::ReportChanged,
            b"daemon_restart_unavailable" => Self::DaemonRestartUnavailable,
            b"daemon_restart_failed" => Self::DaemonRestartFailed,
            b"speech_not_configured" => Self::SpeechNotConfigured,
            b"speech_address_refused" => Self::SpeechAddressRefused,
            b"speech_sign_in_refused" => Self::SpeechSignInRefused,
            b"speech_unreachable" => Self::SpeechUnreachable,
            b"speech_failed" => Self::SpeechFailed,
            b"speech_changed" => Self::SpeechChanged,
            b"speech_busy" => Self::SpeechBusy,
            b"voice_disabled" => Self::VoiceDisabled,
            b"voice_not_configured" => Self::VoiceNotConfigured,
            b"voice_busy" => Self::VoiceBusy,
            b"voice_session_not_found" => Self::VoiceSessionNotFound,
            b"voice_sign_in_refused" => Self::VoiceSignInRefused,
            b"voice_unreachable" => Self::VoiceUnreachable,
            b"voice_failed" => Self::VoiceFailed,
            b"voice_changed" => Self::VoiceChanged,
            b"voice_sdp_exchange_failed" => Self::VoiceSdpExchangeFailed,
            b"voice_tool_denied" => Self::VoiceToolDenied,
            b"voice_tool_timeout" => Self::VoiceToolTimeout,
            b"voice_tool_confirmation_required" => Self::VoiceToolConfirmationRequired,
            b"voice_tool_rate_limited" => Self::VoiceToolRateLimited,
            b"device_code_needs_passphrase" => Self::DeviceCodeNeedsPassphrase,
            b"device_code_unreachable" => Self::DeviceCodeUnreachable,
            b"device_code_ended" => Self::DeviceCodeEnded,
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
            b"unsupported_managed_arguments" => {
                ManagedResumeCause::UnsupportedManagedArguments(managed_resume_selector(headers))
            }
            b"opencode_schema_unattested" => ManagedResumeCause::OpenCodeSchemaUnattested,
            b"pi_transcript_binding_required" => ManagedResumeCause::PiTranscriptBindingRequired,
            b"pi_pinned_fork_unsupported" => ManagedResumeCause::PiPinnedForkUnsupported,
            b"omp_transcript_binding_required" => ManagedResumeCause::OmpTranscriptBindingRequired,
            b"codex_conversation_unverified" => ManagedResumeCause::CodexConversationUnverified,
            b"fork_parent_missing" => ManagedResumeCause::ForkParentMissing,
            b"plugin_replaced" => ManagedResumeCause::PluginReplaced,
            b"previous_probe_failed" => ManagedResumeCause::PreviousProbeFailed,
            b"previous_probe_failed_in_sandbox_transcript" => {
                ManagedResumeCause::PreviousProbeFailedInSandboxTranscript
            }
            b"automatic_resume_disabled" => ManagedResumeCause::AutomaticResumeDisabled,
            _ => ManagedResumeCause::ExecutionContextUnattested,
        },
        _ => ManagedResumeCause::ExecutionContextUnattested,
    }
}

fn managed_resume_selector(headers: &HeaderMap) -> Option<&'static str> {
    let value = single_header(headers, MANAGED_RESUME_ARGUMENT_HEADER)?;
    ManagedResumeCause::session_selector(value.to_str().ok()?)
}

pub(crate) fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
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

macro_rules! session_selectors {
    ($($selector:literal),+) => {
        impl ManagedResumeCause {
            pub fn session_selector(word: &str) -> Option<&'static str> {
                match word {
                    $($selector => Some($selector),)+
                    _ => None,
                }
            }

            fn unsupported_arguments_message(selector: Option<&str>) -> &'static str {
                match selector {
                    $(Some($selector) => concat!(
                        "Managed resume refused: session selector ",
                        $selector,
                        " in the command or arguments.\n",
                        "Conversation preserved. Remove it, with any value, in the TUI Restart dialog,\n",
                        "then restart.\n",
                        fresh_recovery_footer!()
                    ),)+
                    _ => recovery_message!(
                        "Managed resume refused: unsupported command or arguments.\n\
                         Remove native selectors and unsupported context overrides."
                    ),
                }
            }
        }
    };
}

session_selectors!(
    "-c",
    "--continue",
    "-r",
    "--from-pr",
    "--teleport",
    "--cloud",
    "--remote",
    "--fork-session",
    "--resume",
    "--session",
    "--session-id",
    "--restore",
    "--fork",
    "resume",
    "fork"
);

/// Finite reasons safe to present without exposing native diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManagedResumeCause {
    #[error("wrapper execution contract is missing")]
    WrapperContractRequired,
    #[error("managed command or arguments cannot be attested")]
    UnsupportedManagedArguments(Option<&'static str>),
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
    #[error("the parent of a fork with no conversation of its own is missing")]
    ForkParentMissing,
    #[error("the plugin that ran this conversation no longer provides its agent")]
    PluginReplaced,
    #[error("the previous resume probe failed")]
    PreviousProbeFailed,
    #[error("the previous resume probe failed and the sandbox transcript cannot be rebound")]
    PreviousProbeFailedInSandboxTranscript,
    #[error("automatic resume is disabled")]
    AutomaticResumeDisabled,
    #[error("native execution context cannot be attested")]
    ExecutionContextUnattested,
}

impl ManagedResumeCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WrapperContractRequired => "wrapper_contract_required",
            Self::UnsupportedManagedArguments(_) => "unsupported_managed_arguments",
            Self::OpenCodeSchemaUnattested => "opencode_schema_unattested",
            Self::PiTranscriptBindingRequired => "pi_transcript_binding_required",
            Self::PiPinnedForkUnsupported => "pi_pinned_fork_unsupported",
            Self::OmpTranscriptBindingRequired => "omp_transcript_binding_required",
            Self::CodexConversationUnverified => "codex_conversation_unverified",
            Self::ForkParentMissing => "fork_parent_missing",
            Self::PluginReplaced => "plugin_replaced",
            Self::PreviousProbeFailed => "previous_probe_failed",
            Self::PreviousProbeFailedInSandboxTranscript => {
                "previous_probe_failed_in_sandbox_transcript"
            }
            Self::AutomaticResumeDisabled => "automatic_resume_disabled",
            Self::ExecutionContextUnattested => "execution_context_unattested",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::WrapperContractRequired => recovery_message!(
                "Managed resume refused: wrapper contract missing.\n\
                 Restore truthful session.agent_execution_as and\n\
                 session.agent_config_dir in trusted global/profile config.\n\
                 Both must match the original agent and store.\n\
                 Keep the Native conversation ID while repairing this configuration.\n\
                 Fresh abandons pending AoE input without replay and omits AoE restore flags.\n\
                 An undeclared wrapper may still restore its own history; Fresh does not promise a new native conversation."
            ),
            Self::UnsupportedManagedArguments(selector) => {
                Self::unsupported_arguments_message(selector)
            }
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
            Self::ForkParentMissing => concat!(
                "Managed resume refused: this fork has no conversation of its own and\n",
                "its parent conversation is gone. Restore the parent, then retry.\n",
                fresh_recovery_footer!()
            ),
            Self::PluginReplaced => concat!(
                "Managed resume refused: the plugin that ran this conversation no longer\n",
                "provides this agent. The AoE log names the plugin.\n",
                "Conversation preserved. Restore that plugin, then retry.\n",
                fresh_recovery_footer!()
            ),
            Self::PreviousProbeFailed => recovery_message!(
                "Managed resume refused: the previous resume probe failed.\n\
                 A qualified persistent pin can be retried manually."
            ),
            Self::PreviousProbeFailedInSandboxTranscript => concat!(
                "Managed resume refused: the previous resume probe failed.\n",
                "AoE cannot rebind this sandbox transcript. The conversation was preserved.\n",
                fresh_recovery_footer!()
            ),
            Self::AutomaticResumeDisabled => concat!(
                "Managed resume refused: automatic resume is disabled by\n",
                "session.auto_resume_on_restart. Enable it to allow automatic resume,\n",
                "or start or restart the session manually."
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
    fn managed_resume_cause_headers_cannot_expand_or_erase_a_refusal() {
        use ManagedResumeCause::*;
        for (value, expected) in [
            ("wrapper_contract_required", WrapperContractRequired),
            (
                "unsupported_managed_arguments",
                UnsupportedManagedArguments(None),
            ),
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
            ("fork_parent_missing", ForkParentMissing),
            ("plugin_replaced", PluginReplaced),
            (PreviousProbeFailed.as_str(), PreviousProbeFailed),
            (
                PreviousProbeFailedInSandboxTranscript.as_str(),
                PreviousProbeFailedInSandboxTranscript,
            ),
            (AutomaticResumeDisabled.as_str(), AutomaticResumeDisabled),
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
        for (arguments, selector) in [
            (&["--resume"][..], Some("--resume")),
            (&["resume"], Some("resume")),
            (&[], None),
            (&["--resume", "--resume"], None),
            (&["secret-token"], None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                ERROR_CODE_HEADER,
                HeaderValue::from_static("managed_resume_refused"),
            );
            headers.insert(
                MANAGED_RESUME_CAUSE_HEADER,
                HeaderValue::from_static("unsupported_managed_arguments"),
            );
            for argument in arguments {
                headers.append(
                    "aoe-managed-resume-argument",
                    HeaderValue::from_static(argument),
                );
            }
            assert_eq!(
                ApiErrorCode::from_headers(StatusCode::CONFLICT, &headers, false),
                Some(ApiErrorCode::ManagedResumeRefused(
                    UnsupportedManagedArguments(selector)
                )),
                "{arguments:?}"
            );
        }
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
            PluginRecoveryRequired,
            PluginJobActive,
            PluginAlreadyInstalled,
            PluginInactive,
            PluginTerminalNotFound,
            PluginTerminalFailed,
            PluginLinkInvalid,
            NoWorker,
            UnknownCommand,
            PluginCliUnsupported,
            PluginCliContext,
            PluginCliArguments,
            PluginCliReply,
            PluginCliTimeout,
            PluginCliAdmissionTimeout,
            PluginCliWorkerGone,
            UnknownSession,
            NoHost,
            LocalOwnerRequired,
            AgentExtensionRefused,
            AgentExtensionBusy,
            AttachSelectionBusy,
            LifecycleLocked,
            TrashIncomplete,
            LifecycleSuperseded,
            StaleTarget,
            RecoveryRetryRefused,
            GroupMembershipChanged,
            ProfileMismatch,
            PendingTargetGone,
            ApprovalRefused,
            ApprovalUnverifiable,
            ApprovalWakeFailed,
            StartFailed,
            SandboxLoginRequired,
            SandboxLoginUnsupported,
            SandboxRefused,
            ToolSwitchRefused,
            BeforeStartHookFailed,
            SandboxMigrationDeferred,
            SandboxMigrationFailed,
            PurgeFailed,
            TlsRequired,
            ProtocolMismatch,
            RuntimeEpochMismatch,
            SpawnCancelled,
            RestartInProgress,
            ResumeFailed,
            ResumeTargetRefused,
            ImportRefused,
            WorkerNotReady,
            AcpConnectionUnavailable,
            AcpControlStateUnavailable,
            ManagedResumeRefused(ManagedResumeCause::ExecutionContextUnattested),
            LaunchIndeterminate,
            RestoredShellCollision,
            NoRevive,
            CreationTrustChanged,
            CreationCancelled,
            CreationNotPending,
            CreateHookFailed,
            CreateOutcomeUnknown,
            PinSelectionRefused,
            PinNamespaceBusy,
            OutcomeUnconfirmed,
            AcpWorkerRetirementPending,
            CleanupInventoryUnavailable,
            MaintenanceUnavailable,
            CleanupPlanCapacity,
            RenameNotApplied,
            QueueClearNotSaved,
            QueueRemovalWithdrawn,
            WorkingDirMissing,
            BranchNotFound,
            AttachBranchExists,
            AttachResumeBound,
            AttachProjectRefused,
            UnknownImage,
            AgentHooksNotApproved,
            SmartRenameSkipped,
            SmartRenameFailed,
            SmartRenameTimeout,
            GroupNotEmpty,
            GroupSessionsRequired,
            SessionNotRunning,
            InputLineBusy,
            InputLineUnreadable,
            AgentBlocked,
            AgentFolderNotTrusted,
            AgentFolderTrustRefused,
            AgentBypassNotAccepted,
            AgentWaiting,
            SessionArchived,
            SessionTrashed,
            DiffBaseSuperseded,
            SetBaseRepoRefused,
            SetBaseSelectionRefused,
            AccountSwapUnavailable,
            ModelPinned,
            SandboxRequired,
            SandboxConfigUnreadable,
            UnknownAgent,
            AgentUnavailable,
            DefaultAgentUnresolved,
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
            RenameBranchExists,
            RenameBranchShared,
            RenameBranchInvalid,
            RenameBranchProtected,
            RenameBranchNotManaged,
            RenameBranchNotTied,
            HostOnlyAgentInSandbox,
            HostOnlyAgentWorkerStopped,
            PullReplaced,
            PullDisabled,
            InvalidSnoozeDuration,
            SessionNotFound,
            AmbiguousSession,
            SurfaceUnavailable,
            ProjectNotFound,
            ProfileNotFound,
            InvalidMcpToggleKey,
            McpServerUnsupported,
            McpServerNotOwned,
            McpServerNotFound,
            McpServerExists,
            McpChoiceNotRecorded,
            McpProjectRequired,
            McpLoginInvalid,
            McpLoginNotFound,
            McpLoginExpired,
            McpLoginRateLimited,
            McpAuthFailed,
            McpServerNoLoginNeeded,
            ReplacedBinaryRejected,
            ReportChanged,
            DaemonRestartUnavailable,
            DaemonRestartFailed,
            SpeechNotConfigured,
            SpeechAddressRefused,
            SpeechSignInRefused,
            SpeechUnreachable,
            SpeechFailed,
            SpeechChanged,
            SpeechBusy,
            VoiceBusy,
            VoiceChanged,
            VoiceDisabled,
            VoiceFailed,
            VoiceNotConfigured,
            VoiceSdpExchangeFailed,
            VoiceSessionNotFound,
            VoiceSignInRefused,
            VoiceToolConfirmationRequired,
            VoiceToolDenied,
            VoiceToolRateLimited,
            VoiceToolTimeout,
            VoiceUnreachable,
            DeviceCodeNeedsPassphrase,
            DeviceCodeUnreachable,
            DeviceCodeEnded,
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
