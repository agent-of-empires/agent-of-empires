//! Shared wire types for the daemon REST API.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{SessionScope, View};

/// Current `AgentProfileWire` shape version. Bump when a field is renamed, removed or retyped.
pub const WIRE_VERSION: u32 = 3;

/// `SpecialTitles` as sent to clients.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SpecialTitlesWire {
    pub skill_names: Vec<String>,
    pub workflow_names: Vec<String>,
}

/// Choices that ask for typed text, matched on the client's frame: picking one with Enter opens a
/// phone's keyboard.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FreeTextOptionsWire {
    /// The marker drawn before the highlighted option.
    pub selected: String,
    pub labels: Vec<String>,
}

/// How a user signs the agent in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SignInWire {
    pub command: String,
    pub api_key_env: String,
    /// Replaces `command` in a sandboxed session.
    pub sandbox_command: Option<String>,
}

/// A hint shown for a startup error whose message contains `match`, ignoring case.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StartupErrorHintWire {
    #[serde(rename = "match")]
    pub pattern: String,
    pub title: String,
    /// Plain text.
    pub body: String,
    pub docs_url: Option<String>,
}

/// The client-facing agent profile, sent on each session as `agent_profile`.
/// The lifecycle and one-shot banner patterns are not part of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct AgentProfileWire {
    /// Shape version, see [`WIRE_VERSION`].
    pub v: u32,
    pub key: String,
    pub parent_meta_namespaces: Vec<String>,
    pub clear_aliases: Vec<String>,
    pub compact_aliases: Vec<String>,
    pub clear_requires_driven_reset: bool,
    pub supports_exit_plan_mode: bool,
    pub supports_wakeup_tools: bool,
    pub emits_heartbeat_keepalives: bool,
    pub yolo_mode_id: Option<String>,
    pub supports_subagents: bool,
    pub todos: bool,
    pub skills: bool,
    pub legacy_mode_fallback: bool,
    pub subagent_tool_names: Vec<String>,
    pub mcp_prefixes: Vec<String>,
    /// Joins the server and the tool in an MCP call's title, such as `": "` in `aoe: send`.
    pub mcp_title_separator: Option<String>,
    /// Tool names per card kind; kinds without aliases are absent.
    pub card_aliases: std::collections::BTreeMap<String, Vec<String>>,
    pub special_titles: SpecialTitlesWire,
    pub memory_path_regex: Option<String>,
    /// The regex comes from a plugin, so clients bound the path they run it over.
    pub memory_path_bounded: bool,
    pub mobile_monitor_only: bool,
    pub free_text_options: Option<FreeTextOptionsWire>,
    /// Without a reset time, the usage-limit banner quotes the agent's own status.
    pub use_agent_wording: bool,
    pub sign_in: Option<SignInWire>,
    pub startup_error_hints: Vec<StartupErrorHintWire>,
}

impl Default for AgentProfileWire {
    fn default() -> Self {
        Self {
            v: WIRE_VERSION,
            key: "default".into(),
            mcp_prefixes: vec!["mcp__".into()],
            mcp_title_separator: Default::default(),
            parent_meta_namespaces: Default::default(),
            clear_aliases: Default::default(),
            compact_aliases: Default::default(),
            clear_requires_driven_reset: Default::default(),
            supports_exit_plan_mode: Default::default(),
            supports_wakeup_tools: Default::default(),
            emits_heartbeat_keepalives: Default::default(),
            yolo_mode_id: Default::default(),
            supports_subagents: Default::default(),
            todos: Default::default(),
            skills: Default::default(),
            legacy_mode_fallback: Default::default(),
            subagent_tool_names: Default::default(),
            card_aliases: Default::default(),
            special_titles: Default::default(),
            memory_path_regex: Default::default(),
            memory_path_bounded: Default::default(),
            mobile_monitor_only: Default::default(),
            free_text_options: Default::default(),
            use_agent_wording: true,
            sign_in: Default::default(),
            startup_error_hints: Default::default(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct InstallPreviewBody {
    pub source: String,
    #[serde(default)]
    pub dev: bool,
}

#[derive(Serialize, Deserialize)]
pub struct StartInstallBody {
    pub source: String,
    #[serde(default)]
    pub dev: bool,
    pub expected_fingerprint: String,
}

#[derive(Serialize, Deserialize)]
pub struct ApplyUpdateBody {
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginJobKind {
    Install,
    Update,
    Uninstall,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PluginJobStatus {
    Running,
    Succeeded,
    Failed { error: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginJob {
    pub id: String,
    pub kind: PluginJobKind,
    pub target: String,
    pub status: PluginJobStatus,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub struct PluginJobAccepted {
    pub job_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct PluginJobLog {
    #[serde(default)]
    pub path: String,
    pub exists: bool,
    pub tail: String,
    pub lines_returned: usize,
    pub truncated: bool,
}

#[derive(Serialize, Deserialize)]
pub struct PluginJobResponse {
    pub job: PluginJob,
    pub log: PluginJobLog,
}

/// One repository's branch base in a creation request.
#[derive(Serialize, Deserialize)]
pub struct RepoBaseInput {
    pub repo: String,
    pub base_branch: String,
}

#[derive(Serialize, Deserialize)]
pub struct CreationTrustRequest {
    pub path: String,
    pub profile: Option<String>,
    #[serde(default)]
    pub scratch: bool,
    #[serde(default)]
    pub generated_worktree_branch: Option<String>,
    #[serde(default)]
    pub create_new_branch: bool,
}

/// Captured configuration, rechecked before approval or provisioning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreationTrustFingerprint {
    pub project_path: String,
    pub base_hooks_hash: String,
    pub hooks_hash: Option<String>,
    pub mcp_hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreationTrustReview {
    pub fingerprint: CreationTrustFingerprint,
    pub merged_hooks: crate::HooksConfig,
    pub repo_hooks: crate::HooksConfig,
    pub mcp_summaries: Vec<String>,
    pub hooks_need_trust: bool,
    pub mcp_need_trust: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct CreationOutput {
    pub stage: String,
    pub hook: Option<String>,
    pub output: Vec<String>,
}

/// Additional selection intent used by the CLI. All paths refer to the Daemon host.
#[derive(Default, Serialize, Deserialize)]
pub struct CliCreationOptions {
    pub parent: Option<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    pub command: Option<String>,
    pub fork_source: Option<String>,
    #[serde(default)]
    pub generated_name: bool,
    #[serde(default)]
    pub no_submodules: bool,
    /// `None` follows `worktree.workspace_by_default` on the Daemon host.
    #[serde(default)]
    pub workspace: Option<bool>,
    /// Skip `sandbox.enabled_by_default` on the Daemon host.
    #[serde(default)]
    pub no_sandbox: bool,
    pub worktree_path_id: Option<String>,
}

/// Published suggestion that started a session. The server sets the profile,
/// and stamps `source_url` from the published item rather than taking it from
/// the request, so a Session remembers what it was started for even after the
/// item is gone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuggestionOrigin {
    pub provider_id: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

/// Suggestion that started a session, with the provider's display name
/// resolved by the Daemon for a readable link label.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct SessionSuggestion {
    pub provider_id: String,
    /// The provider's manifest name, falling back to `provider_id` when the
    /// provider is no longer installed.
    #[serde(default)]
    pub provider_name: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct CreateSessionBody {
    pub title: Option<String>,
    #[serde(default)]
    pub title_typed: bool,
    pub size: Option<TerminalSize>,
    pub path: String,
    pub tool: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub yolo_mode: bool,
    /// An explicit branch also opts into worktree creation.
    #[serde(default)]
    pub worktree_enabled: bool,
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub create_new_branch: bool,
    /// Used only for new branches; empty selects the repository default.
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Omitted is off, except that a Structured fork follows its source session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    #[serde(default)]
    pub extra_args: String,
    #[serde(default)]
    pub sandbox_image: Option<String>,
    /// Force-pull the Sandbox image before the create hooks, even when it exists locally.
    #[serde(default)]
    pub pull_latest_image: bool,
    #[serde(default)]
    pub extra_env: Vec<String>,
    /// Host-only env for `host_hooks.before_start`; never enters the container. Sandbox only.
    #[serde(default)]
    pub hook_env: Vec<String>,
    #[serde(default)]
    pub extra_repo_paths: Vec<String>,
    /// Create the worktree inside a workspace directory even with no extra repos.
    #[serde(default)]
    pub workspace: bool,
    /// Repository names or paths override the shared base_branch.
    #[serde(default)]
    pub repo_bases: Vec<RepoBaseInput>,
    #[serde(default)]
    pub command_override: String,
    #[serde(default)]
    pub custom_instruction: Option<String>,
    /// Typed into the agent as its first turn, only once it is ready.
    #[serde(default)]
    pub initial_prompt: Option<String>,
    /// Untrusted source text the user chose to append to `initial_prompt`; omitted is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_text: Option<String>,
    /// Suggestion this session starts from; omitted by "Start another".
    #[serde(default)]
    pub suggestion: Option<SuggestionOrigin>,
    pub profile: Option<String>,
    /// An explicit view requires an ACP-capable agent. Omitted asks the Daemon for the
    /// Agent's configured default view, which is terminal when that Agent cannot run
    /// Structured view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<crate::View>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub agent_model: Option<String>,
    #[serde(default)]
    pub agent_effort: Option<String>,
    /// Provision a scratch directory instead of path; excludes worktrees and extra repos.
    #[serde(default)]
    pub scratch: bool,
    /// Omit to refuse unapproved hooks, false to skip untrusted hooks/MCP, true to approve.
    /// Skipping preserves already-trusted repository hooks and MCP.
    #[serde(default)]
    pub trust_hooks: Option<bool>,
    /// Require the reviewed configuration to remain unchanged before provisioning.
    #[serde(default)]
    pub trust_review: Option<CreationTrustFingerprint>,
    /// Skip every `on_create` hook and tag the session `created_without_setup`. The trust
    /// decision and the other hook types still apply.
    #[serde(default)]
    pub skip_on_create: bool,
    /// Resume a Claude conversation through ACP; path must be its original cwd.
    #[serde(default)]
    pub import_acp_session_id: Option<String>,
    /// Provider conversation ID to fork, mutually exclusive with other sources.
    #[serde(default)]
    pub fork_from: Option<String>,
    /// Canonical AoE row to fork without supplying its provider conversation ID.
    #[serde(default)]
    pub fork_session_id: Option<String>,
    /// Completion callback; private and loopback destinations are refused.
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Persisted replay key, retained until the created row is hard-deleted.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Make the new session a sub-session of this one. Its group defaults to the parent's.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// The new session's own `mcp.access` level; absent means `inherit`.
    #[serde(default)]
    pub mcp_access: Option<crate::McpAccess>,
    /// Set on a retry: the `create_boot_id` of the daemon the first attempt went to. A
    /// daemon that does not know the key and did not take that attempt cannot tell
    /// whether it ran, so it refuses rather than run it, and its hooks, again.
    #[serde(default)]
    pub retry_origin: Option<String>,
    /// CLI selection and deferred-launch policy; omission retains API launch behavior.
    #[serde(default)]
    pub cli: Option<CliCreationOptions>,
}

#[derive(Serialize, Deserialize)]
pub struct RenameSessionBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub rename_branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<CliRenameOptions>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliRenameOptions {
    pub expected_profile: String,
    /// Exact branch name, independent of the title and worktree directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenameOutcome {
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<CliRenameOutcome>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CliRenameOutcome {
    pub old_title: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_branch: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SetWorktreeNameBody {
    pub name: String,
    #[serde(default)]
    pub rename_branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorktreeEditOutcome {
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_branch: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopTerminalBody {
    pub expected_profile: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionIdBody {
    pub expected_profile: String,
    pub expected_title: String,
    pub expected_created_at: String,
    pub expected_generation: u64,
    pub expected_view: View,
    pub session_id: String,
    pub store: Option<std::path::PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionImportPlanBody {
    pub profile: Option<String>,
    /// Absolute roots on the Daemon host; None means all projects.
    pub roots: Option<Vec<std::path::PathBuf>>,
    /// Absolute Claude store selected by the local Unix peer.
    pub claude_config_dir: std::path::PathBuf,
    pub structured: bool,
    pub group: Option<String>,
    pub prepare_apply: bool,
    pub launch: bool,
    pub size: Option<TerminalSize>,
}

#[derive(Serialize, Deserialize)]
pub struct SessionImportCandidate {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: String,
}

#[derive(Serialize, Deserialize)]
pub struct SessionImportPlan {
    pub plan_id: Option<String>,
    pub candidates: Vec<SessionImportCandidate>,
    pub already_imported: usize,
    pub missing_cwd: usize,
    pub limit: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyMaintenancePlanBody {
    pub plan_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct SessionImportOutcome<T = serde_json::Value> {
    pub created_ids: Vec<String>,
    pub skipped_paths: Vec<String>,
    pub launch_selection: Option<ImportLaunchSelection<T>>,
    #[serde(default)]
    pub reconciliation_required: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ImportLaunchSelection<T = serde_json::Value> {
    pub epoch: String,
    pub profile: String,
    pub targets: Vec<(String, T)>,
    pub size: Option<TerminalSize>,
}

#[derive(Serialize, Deserialize)]
pub struct ImportedSessionLaunch {
    #[serde(default)]
    pub id: String,
    pub title: String,
    pub failure: Option<String>,
    #[serde(default)]
    pub unconfirmed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeCleanupPlanBody {
    pub profile: Option<String>,
    pub directory: std::path::PathBuf,
    pub prepare_apply: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneHistoryBody {
    pub before_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneHistoryPlan {
    pub events: u64,
    pub sessions: u64,
    pub store_bytes: u64,
    pub unused_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneHistoryResult {
    Shrunk,
    NotShrunk,
    DeleteFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneHistoryOutcome {
    pub events: u64,
    pub sessions: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub result: PruneHistoryResult,
}

#[derive(Serialize, Deserialize)]
pub struct CleanupCheckout {
    pub path: String,
    pub branch: Option<String>,
    pub changed: bool,
}

#[derive(Serialize, Deserialize)]
pub struct WorktreeCleanupPlan {
    pub plan_id: Option<String>,
    pub sessions: Vec<OrphanSessionCandidate>,
    #[serde(default)]
    pub unchecked_sessions: Vec<UncheckedOrphanSession>,
    #[serde(default)]
    pub more_unchecked_sessions: usize,
    pub worktrees: Vec<CleanupCheckout>,
    pub protected: Vec<CleanupCheckout>,
    pub worktrees_unchecked: bool,
}

#[derive(Serialize, Deserialize)]
pub struct WorktreeCleanupOutcome {
    pub removed_sessions: usize,
    pub busy_sessions: Vec<String>,
    #[serde(default)]
    pub kept_sessions: Vec<KeptOrphanSession>,
    pub removed_worktrees: usize,
    pub worktrees: Vec<CleanupCheckoutResult>,
    pub worktrees_unchecked: bool,
}

#[derive(Serialize, Deserialize)]
pub struct CleanupCheckoutResult {
    pub path: String,
    pub status: CleanupCheckoutStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CleanupCheckoutStatus {
    Removed,
    InUse,
    Changed { repo: String },
    PurgeUnavailable,
    PurgeInProgress,
    Replaced,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopTerminalOutcome {
    AlreadyStopped,
    Stopped,
}

#[derive(Serialize, Deserialize)]
pub struct AttachProjectBody {
    pub project: String,
    #[serde(default)]
    pub attach_existing_branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AttachedProject {
    pub name: String,
    pub worktree_path: String,
    pub branch: String,
    pub branch_created: bool,
    pub moved_to: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AttachedWorkerOutcome {
    Restarted,
    NotRunning,
    RestartFailed { message: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AttachProjectOutcome {
    pub attached: AttachedProject,
    pub warnings: Vec<String>,
    pub worker: AttachedWorkerOutcome,
}

/// A profile-scoped group path. A Session move can use an empty path to clear its group.
/// Registry operations require an explicit path, not a synthetic sidebar section.
#[derive(Debug, Serialize, Deserialize)]
pub struct GroupLocation {
    pub profile: String,
    pub path: String,
}

/// `POST /api/groups`. With `sessions`, the Group is created and those Sessions move
/// into it in one commit, so it never exists empty.
#[derive(Debug, Serialize, Deserialize)]
pub struct CreateGroupBody {
    #[serde(flatten)]
    pub group: GroupLocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
pub struct MoveGroupBody {
    pub source: GroupLocation,
    pub target: GroupLocation,
    /// Every Session in the source profile whose group path is `source` or under it, trashed, archived and hidden
    /// ones included; a different set is refused with `group_membership_changed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_session_ids: Option<Vec<String>>,
}
/// Replace the shared Custom order of rows (workspace ids), of Repository headers
/// (repository paths), or both; an absent list keeps its value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceOrderingPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repositories: Option<Vec<String>>,
    /// The stored orders this replacement was built from. When either differs from the
    /// stored one, the write is refused with 409 so it cannot undo a peer's change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<WorkspaceOrderingBase>,
    /// The sort this write was built under, refused with 409 like `base` once it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sort: Option<crate::SortOrder>,
    /// Group paths per profile in the order this write was built under, refused with 409
    /// once the paths both it and the stored order name stand among their siblings in
    /// another order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_groups: Option<std::collections::BTreeMap<String, Vec<String>>>,
}

/// The row order a move under any sort but Custom shows, which it commits as the shared
/// Custom order with the move. The move is refused as stale once `base` or `groups` no
/// longer matches what is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenOrder {
    pub order: Vec<String>,
    pub base: WorkspaceOrderingBase,
    /// The profile's stored group paths, in stored order, which `headers` or `siblings`
    /// replace.
    pub groups: Vec<String>,
    /// The Repository header order shown, committed with `order` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repositories: Option<Vec<String>>,
}

/// The stored row and Repository header orders, as published in a runtime snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceOrderingBase {
    pub order: Vec<String>,
    pub repositories: Vec<String>,
}

/// Change the shared grouping, the sort, the web plugin sort marker, or several; an
/// absent field keeps its value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarViewPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<crate::GroupByMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<crate::SortOrder>,
    /// The sort this write replaces, refused with 409 once it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sort: Option<crate::SortOrder>,
    /// The sending Client's kind, recorded as `changed_by` when the grouping or sort changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<crate::ClientKind>,
    /// `null` clears the marker; a web patch that sets `sort` clears it too.
    #[serde(
        default,
        deserialize_with = "deserialize_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_plugin_sort: Option<Option<String>>,
}

/// Reads a present `null` as `Some(None)`, so it differs from an absent field.
fn deserialize_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
pub struct CollapseGroupBody {
    pub group: GroupLocation,
    pub collapsed: bool,
}

#[derive(Serialize, Deserialize)]
pub struct HideGroupBody {
    pub group: GroupLocation,
    pub hidden: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteGroupMode {
    EmptyOnly,
    KeepSessions,
    MoveToParent,
    DeleteSessions,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteGroupBody {
    pub group: GroupLocation,
    pub mode: DeleteGroupMode,
    #[serde(default)]
    pub cleanup: DeleteSessionBody,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GroupSessionOutcome {
    pub id: String,
    #[serde(flatten)]
    pub outcome: PurgeOutcome,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupSessionFailureCode {
    LifecycleBusy,
    Superseded,
    PurgeFailed,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GroupSessionFailure {
    pub id: String,
    pub code: GroupSessionFailureCode,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OrphanSessionPlanBody {
    pub profile: Option<String>,
    pub prepare_apply: bool,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrphanSessionPlan {
    pub profile: String,
    pub sessions: Vec<OrphanSessionCandidate>,
    pub plan_id: Option<String>,
    pub total_candidates: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<UncheckedOrphanSession>,
    #[serde(default)]
    pub more_unchecked: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UncheckedOrphanSession {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrphanSessionCandidate {
    pub id: String,
    pub title: String,
    pub missing_path: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrphanSessionApplyBody {
    pub plan_id: String,
    #[serde(default)]
    pub discard: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrphanSessionOutcome {
    pub removed: Vec<String>,
    pub kept: Vec<KeptOrphanSession>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct KeptOrphanSession {
    pub id: String,
    pub reason: OrphanSessionKeepReason,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanSessionKeepReason {
    Busy,
    Changed,
    WorkerUnretired,
    TerminalUnretired,
    SandboxUnretired,
    HistoryRetained,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EmptyTrashBody {
    pub profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EmptyTrashOutcome {
    pub sessions: Vec<GroupSessionOutcome>,
    pub failures: Vec<GroupSessionFailure>,
}

/// The unused sessions a client shows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveUnusedBody {
    pub ids: Vec<String>,
}

/// A session used in the meantime is left alone and is in neither list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveUnusedOutcome {
    pub archived: Vec<String>,
    /// Not archived, or not known to be.
    pub failed: Vec<String>,
    /// The daemon already archives unused sessions by itself, so a client need not offer it.
    pub automatic: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteGroupOutcome {
    pub sessions: Vec<GroupSessionOutcome>,
    pub failures: Vec<GroupSessionFailure>,
    pub group_removed: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveDirection {
    Up,
    Down,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum ReorderBody {
    /// Carry a session into a neighbouring group, at the edge it enters from: moving
    /// `Down` it lands before the group's first row, `Up` after its last. A move within one
    /// group rewrites the shared order instead (`PUT /api/workspace-ordering`), or, to keep
    /// the headers on screen, omits `destination`.
    Session {
        id: String,
        profile: String,
        source_group: String,
        /// Omitted, the row stays and the move commits only `headers`, which it then
        /// requires (a body with neither is refused with 400), and `freeze`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<String>,
        direction: MoveDirection,
        /// Every header path in the order the Client shows them, which the stored group
        /// order then keeps. Omitted, the stored order stays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        freeze: Option<FrozenOrder>,
    },
    Group {
        group: GroupLocation,
        direction: MoveDirection,
        /// The group's sibling paths in the order the Client shows them, which the move
        /// starts from and the stored order then keeps. Omitted, it starts from the stored
        /// order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        siblings: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        freeze: Option<FrozenOrder>,
        /// The profile's Group paths in the order the move was built under; the move is
        /// refused as stale once the paths both this and the stored order name stand among
        /// their siblings in another order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<Vec<String>>,
        /// The sort the move was built under; the move is refused as stale once the shared
        /// sort is another.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_sort: Option<crate::SortOrder>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReorderOutcome {
    Moved { destination: Option<GroupLocation> },
    AtEdge,
    Stale,
}

#[derive(Serialize, Deserialize)]
pub struct CreateProfileBody {
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct RenameProfileBody {
    pub new_name: String,
}

#[derive(Serialize, Deserialize)]
pub struct DefaultProfileBody {
    pub name: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct DeleteProfileQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_default: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct CreateProjectBody {
    /// Profile placement or cross-scope conflict-check context, even for global writes.
    pub profile: String,
    pub scope: crate::ProjectScope,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub allow_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_base_branch: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "crate::ProjectOverrides::is_empty")]
    pub overrides: crate::ProjectOverrides,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToggleTarget {
    Global,
    Profile,
    Project,
    Session,
}

impl McpToggleTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Profile => "profile",
            Self::Project => "project",
            Self::Session => "session",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToggleLayer {
    Session,
    Project,
    Profile,
    Global,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpPluginListStatus {
    Offered,
    NoAnswer,
    NotRunning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToggleList {
    pub rows: Vec<McpToggleRow>,
    pub plugins: Vec<McpPluginListing>,
    #[serde(default)]
    pub layers_unreadable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPluginListing {
    pub plugin_id: String,
    pub status: McpPluginListStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToggleRow {
    pub key: String,
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub builtin: bool,
    pub enabled: bool,
    pub decided_by: McpToggleLayer,
    pub shadowed_by: Option<String>,
    pub unknown: bool,
    pub plugin_status: Option<McpPluginListStatus>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loses_collision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited: Option<McpToggleInherited>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<McpToggleInherited>,
    /// The queried layer stores tool switches for this key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_tool_switches: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToggleInherited {
    pub enabled: bool,
    pub decided_by: McpToggleLayer,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpToggleQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpToolQuery {
    /// A server's toggle key, or empty for the groups of all servers.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The tools of an earlier listing, so the server is not started again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<Vec<McpKnownTool>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpKnownTool {
    pub name: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpSwitchState {
    pub enabled: bool,
    pub decided_by: McpToggleLayer,
    /// What the queried layer itself stores.
    pub own: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolRow {
    pub name: String,
    /// `None` for a stored switch of a tool the server did not list.
    pub read_only: Option<bool>,
    #[serde(flatten)]
    pub state: McpSwitchState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolList {
    pub read: McpSwitchState,
    pub write: McpSwitchState,
    pub tools: Vec<McpToolRow>,
    /// Why the server's own tools are missing.
    pub error: Option<String>,
    /// Listing again cannot help.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_retry: bool,
    /// The repository's `.mcp.json` replaces this server here, so no switch reaches it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaced_by_project: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToggleWrite {
    pub key: String,
    /// Required; `null` resets the key to inherit.
    #[serde(deserialize_with = "Option::deserialize")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Switches this tool of `key` instead of the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Switches a tool group of `key`, or of all servers when `key` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<crate::McpToolGroup>,
    /// With a `null` `enabled`: clear the server's switch and all its tool switches.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_tools: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpLoginStart {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_mode: Option<McpRedirectRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRedirectRequest {
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRedirectMode {
    Daemon,
    Paste,
}

/// A one-time code that signs in a new device, as answered to the device that made it.
#[derive(Clone, Serialize, Deserialize)]
pub struct NewDeviceCode {
    pub id: String,
    pub code: String,
    /// Where the new device can open the dashboard.
    pub address: String,
    /// `address` with the code after `#`.
    pub link: String,
    /// None from a Daemon built without the dashboard.
    pub qr_svg: Option<String>,
    pub expires_in_secs: u64,
}

impl std::fmt::Debug for NewDeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewDeviceCode")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

/// What the device that made a code sees of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeviceCodeStatus {
    Open {
        expires_in_secs: u64,
    },
    Claimed {
        number: u8,
        user_agent: String,
        ip: String,
        expires_in_secs: u64,
    },
    Allowed,
    SignedIn,
    /// Too many wrong codes ended it.
    TooManyGuesses,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct McpLoginStarted {
    pub attempt_id: String,
    pub authorization_url: String,
    pub redirect_mode: McpRedirectMode,
}

impl std::fmt::Debug for McpLoginStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpLoginStarted")
            .field("redirect_mode", &self.redirect_mode)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct McpLoginComplete {
    pub attempt_id: String,
    pub redirect_url: String,
}

impl std::fmt::Debug for McpLoginComplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpLoginComplete { <redacted> }")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLoginCompleted {
    pub id: String,
    pub server: String,
    pub provenance: String,
    pub verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLoginAttemptState {
    Pending,
    LoggedIn,
    Failed,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLoginAttemptStatus {
    pub status: McpLoginAttemptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLoginUnusedReason {
    AuthorizationHeader,
    UnsupportedTransport,
    InvalidUrl,
    UrlChanged,
    ServerRemoved,
    ProjectConfigUntrusted,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLoginSummary {
    pub id: String,
    pub server: String,
    pub provenance: String,
    pub project: Option<String>,
    pub resource_origin: String,
    pub needs_login: bool,
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused_reason: Option<McpLoginUnusedReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLoginList {
    pub logins: Vec<McpLoginSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLoginSupport {
    Required,
    NotRequired,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLoginAction {
    LogIn,
    LogInAgain,
    CheckLogin,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLogoutResult {
    pub revocation_failed: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct TerminalSize {
    pub cols: std::num::NonZeroU16,
    pub rows: std::num::NonZeroU16,
}

#[derive(Default, Serialize, Deserialize)]
pub struct StartSessionBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TerminalSize>,
    /// Refuses a pane whose program ended instead of starting it. `/start` ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_running: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct StartSessionRequest {
    #[serde(flatten)]
    pub start: StartSessionBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_terminal_profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TerminalStartOutcome {
    AlreadyReady,
    Resumed,
    Started,
    AssociationReplaced {
        prior_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_command: Option<String>,
    },
}

/// Explicit relaunch; omitted launch settings preserve the authoritative values.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartSessionBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<crate::SessionRecoveryRequest>,
    pub size: Option<TerminalSize>,
    /// Require a Terminal session in this source profile without moving it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_terminal_profile: Option<String>,
    pub profile: Option<String>,
    pub tool: Option<String>,
    pub command_override: Option<String>,
    pub extra_args: Option<String>,
    #[serde(default)]
    pub unsnooze: bool,
    #[serde(default)]
    pub skip_on_launch: bool,
    #[serde(default)]
    pub bound_hooks: bool,
    #[serde(default)]
    pub discard_sandbox_container: bool,
    /// Refuse, before anything stops, unless `tool` is an account swap that keeps the conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_account_carry: bool,
    /// What the restart sets the session's account pin to. Decided by the daemon from `tool`,
    /// never read from a request.
    #[serde(skip)]
    pub account_pin: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestartOutcome {
    pub lifecycle_generation: u64,
    pub profile: String,
    pub target: Option<TerminalTarget>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartAllBody {
    pub profile: Option<String>,
    pub parallel: usize,
    pub size: Option<TerminalSize>,
    pub caller: Option<RestartAllCaller>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartAllCaller {
    pub context: String,
    pub pane: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestartAllOutcome {
    pub profile: String,
    pub skipped_caller: Option<String>,
    pub targets: Vec<RestartAllTarget>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestartAllTarget {
    pub id: String,
    pub title: String,
    pub outcome: RestartAllTargetOutcome,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RestartAllTargetOutcome {
    Restarted {
        generation: u64,
    },
    Skipped,
    Failed {
        code: String,
        resume_session_id: Option<String>,
    },
    NotAttempted,
    Unconfirmed,
}

#[derive(Debug, Clone, Serialize)]
pub struct StopAuxiliaryBody {
    #[serde(flatten)]
    pub target: crate::AuxiliaryTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<crate::LegacyToolAdoption>,
}

impl<'de> Deserialize<'de> for StopAuxiliaryBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        enum Body {
            Host {
                index: u32,
            },
            Container {
                index: u32,
            },
            Tool {
                tool_name: String,
                #[serde(default)]
                adoption: Option<crate::LegacyToolAdoption>,
            },
        }
        use crate::AuxiliaryTarget;
        let (target, adoption) = match Body::deserialize(deserializer)? {
            Body::Host { index } => (AuxiliaryTarget::Host { index }, None),
            Body::Container { index } => (AuxiliaryTarget::Container { index }, None),
            Body::Tool {
                tool_name,
                adoption,
            } => (AuxiliaryTarget::Tool { tool_name }, adoption),
        };
        Ok(Self { target, adoption })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureToolBody {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TerminalSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<crate::LegacyToolAdoption>,
    /// See [`StartSessionBody::only_if_running`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_running: bool,
}

#[cfg(test)]
mod prompt_origin_tests {
    use super::*;

    #[test]
    fn data_without_a_known_origin_decodes_as_unknown() {
        let row = |extra: &str| -> QueuedPromptEntry {
            serde_json::from_str(&format!(
                r#"{{"id":"q","seq":0,"text":"hi","created_at":"t"{extra}}}"#
            ))
            .unwrap()
        };
        for extra in ["", r#","origin":"from_a_newer_daemon""#] {
            assert_eq!(row(extra).origin, PromptOrigin::Unknown);
        }
        assert_eq!(row(r#","origin":"cli""#).origin, PromptOrigin::Cli);
        assert!(!serde_json::to_string(&row("")).unwrap().contains("origin"));
    }

    #[test]
    fn http_accepts_only_the_three_client_origins() {
        let cases = [
            (Some("dashboard"), PromptOrigin::Dashboard),
            (Some("tui"), PromptOrigin::Tui),
            (Some("cli"), PromptOrigin::Cli),
            (Some("mcp"), PromptOrigin::Unknown),
            (Some("plugin"), PromptOrigin::Unknown),
            (Some("aoe"), PromptOrigin::Unknown),
            (Some("Dashboard"), PromptOrigin::Unknown),
            (None, PromptOrigin::Unknown),
        ];
        for (header, want) in cases {
            assert_eq!(PromptOrigin::from_header_value(header), want, "{header:?}");
        }
    }
}

#[cfg(test)]
mod legacy_tool_body_tests {
    use super::*;

    #[test]
    fn stop_body_decodes_exact_adoption_and_rejects_non_tool_or_unknown_fields() {
        let body = serde_json::json!({
            "kind":"tool", "tool_name":"git|log",
            "adoption": {
                "tmux_session":"aoe_tool_git_log_old_abc12345",
                "identity":{"session_id":"$42", "pane_id":"%42", "pane_pid":4242},
                "server":{"socket":"/fixture-tmux.sock","pid":4242,
                    "birth":{"boot_id":"fixture-boot","start_id":"fixture-server"}},
                "profile":"work", "lifecycle_generation":7,
            },
        });
        let decoded: StopAuxiliaryBody = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), body);
        let mut dead = body.clone();
        dead["adoption"]["identity"]["pane_pid"] = serde_json::Value::Null;
        let decoded: StopAuxiliaryBody = serde_json::from_value(dead.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), dead);
        for bad in [
            serde_json::json!({"kind":"host","index":0,"adoption":body["adoption"]}),
            serde_json::json!({"kind":"tool","tool_name":"git","unexpected":true}),
            serde_json::json!({"kind":"tool","tool_name":"git","adoption":{
                "tmux_session":"x", "identity":{"session_id":"$42", "pane_id":"%42"},
                "server":body["adoption"]["server"],
                "profile":"work","lifecycle_generation":7,
            }}),
        ] {
            assert!(serde_json::from_value::<StopAuxiliaryBody>(bad).is_err());
        }
        let plain: StopAuxiliaryBody =
            serde_json::from_value(serde_json::json!({"kind":"host", "index":0})).unwrap();
        assert_eq!(plain.target, crate::AuxiliaryTarget::Host { index: 0 });
        assert!(plain.adoption.is_none());
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalTargetStatus {
    Created,
    Exists,
    Alive,
    Restarted,
}

/// Host-local foreground process observed in the agent pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPaneIdentity {
    pub pane_id: String,
    pub pane_pid: u32,
    pub foreground_pid: u32,
    pub foreground_birth: crate::ProcessBirthIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_image: Option<String>,
    pub foreground_command: String,
}

/// Opens a plugin page's terminal view.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPageTerminalBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TerminalSize>,
    /// Ends a running program first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart: bool,
    /// See [`StartSessionBody::only_if_running`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_running: bool,
    /// The page's deep-link value, which the plugin's worker gets once the view is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// The color of a plugin's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tone {
    Neutral,
    Info,
    Success,
    Warn,
    Danger,
}

/// What a plugin's page found for a search, checked and cut by the Daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSearchResults {
    /// How many the plugin has, which can be more than `results`.
    pub total: usize,
    pub results: Vec<PluginSearchResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSearchResult {
    pub title: String,
    /// The page's deep-link value.
    pub link: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<PluginSearchStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<crate::time::Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSearchStatus {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    /// A lucide icon name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// Opens a home terminal shell.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeTerminalBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TerminalSize>,
    /// See [`StartSessionBody::only_if_running`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_running: bool,
}

/// Ends a home terminal shell.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseHomeTerminalBody {
    /// The shell that is meant, as [`HomeTerminal::input_pane`] gave it.
    pub input_pane: crate::LegacyToolObservation,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HomeTerminal {
    pub tmux_session: String,
    pub status: TerminalTargetStatus,
    /// See [`PluginPageTerminal::input_pane`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_pane: Option<crate::LegacyToolObservation>,
}

/// The home terminal shells that run, by index.
#[derive(Debug, Serialize, Deserialize)]
pub struct HomeTerminals {
    pub running: Vec<u32>,
    /// The tmux session of shell 0 while it runs, on the Daemon's tmux server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_session: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginPageTerminal {
    pub tmux_session: String,
    pub status: TerminalTargetStatus,
    /// The pane to type into; input is refused once another one replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_pane: Option<crate::LegacyToolObservation>,
    /// The view is open, but the plugin didn't take the link in time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub link_refused: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TerminalTarget {
    pub tmux_session: String,
    pub status: TerminalTargetStatus,
    /// Lifecycle generation observed under the session lock before publication.
    #[serde(default)]
    pub lifecycle_generation: u64,
    /// Source profile observed under the same lock.
    #[serde(default)]
    pub profile: String,
    /// The agent pane's foreground command did not indicate a leftover shell.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_process_confirmed: bool,
    /// Exact tmux pane ID observed for an already-running, process-confirmed agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pane_id: Option<String>,
    /// Foreground identity captured for an already-running, process-confirmed agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pane_identity: Option<AgentPaneIdentity>,
    /// Physical pane confirmed by Ensure, independent of foreground recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_pane: Option<crate::LegacyToolObservation>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalAttachQuery {
    pub identifier: String,
    /// Empty selects the Daemon's default profile.
    pub profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TerminalAttachTarget {
    pub id: String,
    pub profile: String,
    pub lifecycle_generation: u64,
    pub pane: crate::LegacyToolObservation,
    pub pane_birth: crate::ProcessBirthIdentity,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateArchiveBody {
    pub archived: bool,
    /// False preserves tmux panes, not structured workers. Ignored on unarchive.
    #[serde(default = "default_kill_pane")]
    pub kill_pane: bool,
}

#[derive(Serialize, Deserialize)]
pub struct TrashSessionBody {
    /// False preserves tmux panes, not structured workers.
    #[serde(default = "default_kill_pane")]
    pub kill_pane: bool,
    /// Reject a lifecycle change after the caller captured its target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TrashOutcome {
    pub relocation: TrashRelocationOutcome,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrashRelocationOutcome {
    Skipped,
    /// `warning` is set when git is left degraded at the new path.
    Relocated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    Failed {
        reason: String,
    },
    /// The session is trashed but its tmux sessions may still be running.
    TeardownFailed {
        reason: String,
    },
}

fn default_kill_pane() -> bool {
    true
}

impl Default for TrashSessionBody {
    fn default() -> Self {
        Self {
            kill_pane: default_kill_pane(),
            expected_generation: None,
            expected_profile: None,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DeleteSessionBody {
    #[serde(default)]
    pub delete_worktree: bool,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub delete_sandbox: bool,
    #[serde(default)]
    pub force_delete: bool,
    /// Retain the scratch directory while removing its session row.
    #[serde(default)]
    pub keep_scratch: bool,
    /// Reject a row restored before this trash-only purge is reserved.
    #[serde(default)]
    pub expected_trash: bool,
    /// Resolve resource cleanup policy on the daemon from the reserved row.
    #[serde(default)]
    pub use_cleanup_defaults: bool,
    /// Resolve cleanup on the daemon from the reserved row, keeping this caller intent.
    #[serde(default)]
    pub cleanup_intent: Option<crate::CleanupIntent>,
    /// Consent is bound to the trash lifecycle selected by the client.
    #[serde(default)]
    pub expected_trashed_at: Option<crate::time::Timestamp>,
    #[serde(default)]
    pub expected_trash_lifecycle_id: Option<String>,
    #[serde(default)]
    pub expected_generation: Option<u64>,
    /// Retry a recorded failed purge with force.
    #[serde(default)]
    pub force_failed: bool,
    /// Forget a row only after a recorded forced purge failed.
    #[serde(default)]
    pub drop_failed: bool,
}

#[derive(Serialize, Deserialize)]
pub struct AbandonPurgeBody {
    pub expected_generation: std::num::NonZeroU64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PurgeOutcome {
    Deleted {
        messages: Vec<String>,
        cleanup_errors: Vec<String>,
    },
    Kept {
        messages: Vec<String>,
        teardown_started: bool,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum UpdatePinBody {
    Scoped {
        profile: String,
        selector: String,
        // A distinct value key makes older Daemons reject the scoped request.
        select_pinned: bool,
    },
    Unscoped {
        pinned: bool,
    },
}

impl<'de> Deserialize<'de> for UpdatePinBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Keep the scoped form map-only, but allow legacy clients' extra fields.
        #[derive(Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        enum Scoped {
            Request {
                profile: String,
                selector: String,
                select_pinned: bool,
            },
        }

        #[derive(Deserialize)]
        struct Legacy {
            pinned: bool,
            #[serde(
                default,
                rename = "profile",
                deserialize_with = "reject_selector_field"
            )]
            _profile: (),
            #[serde(
                default,
                rename = "selector",
                deserialize_with = "reject_selector_field"
            )]
            _selector: (),
            #[serde(
                default,
                rename = "select_pinned",
                deserialize_with = "reject_selector_field"
            )]
            _select_pinned: (),
        }

        fn reject_selector_field<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
            Err(serde::de::Error::custom(
                "selector field in legacy pin request",
            ))
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Request {
            Scoped(Scoped),
            Legacy(Legacy),
        }

        Ok(match Request::deserialize(deserializer)? {
            Request::Scoped(Scoped::Request {
                profile,
                selector,
                select_pinned,
            }) => Self::Scoped {
                profile,
                selector,
                select_pinned,
            },
            Request::Legacy(Legacy { pinned, .. }) => Self::Unscoped { pinned },
        })
    }
}

pub const PIN_BY_SELECTOR: &str = "by-selector";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLookupError {
    NotFound,
    ProfileNotFound(String),
    Ambiguous {
        count: usize,
        candidates: Vec<(String, String)>,
    },
}

#[derive(Serialize, Deserialize)]
pub struct PinOutcome {
    pub title: String,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateSnoozeBody {
    /// Positive minutes within the shared snooze bounds, or null to unsnooze.
    #[serde(default)]
    pub minutes: Option<u32>,
    /// Snooze for the session profile's configured duration. Excludes `minutes`.
    #[serde(default)]
    pub use_default: bool,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateIgnoredBody {
    pub ignored: bool,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateHiddenBody {
    pub hidden: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ReclaimOwnershipBody {
    /// True takes ownership back by clearing the manager link and the ignore
    /// marker together. Reserved so a future reclaim variant can reuse the
    /// route without silently changing meaning.
    #[serde(default)]
    pub reclaim: bool,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateUnreadBody {
    pub unread: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum UpdateGroupBody {
    /// Assign an implicit group without writing the group registry.
    Assign { group: String },
    /// Retain the destination in the registry after its last Session leaves.
    /// The distinct payload makes older Daemons reject rather than assign implicitly.
    Move {
        destination: GroupLocation,
        identifier: String,
    },
}

impl<'de> Deserialize<'de> for UpdateGroupBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Request {
            // Decode `group` directly so legacy requests keep field-specific errors.
            #[serde(default, deserialize_with = "present_group")]
            group: Option<String>,
            #[serde(flatten)]
            move_fields: MoveFields,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum MoveFields {
            Move {
                destination: GroupLocation,
                identifier: String,
            },
            Other {},
        }

        fn present_group<'de, D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<String>, D::Error> {
            String::deserialize(deserializer).map(Some)
        }

        let Request { group, move_fields } = Request::deserialize(deserializer)?;
        match (group, move_fields) {
            (Some(group), _) => Ok(Self::Assign { group }),
            (
                None,
                MoveFields::Move {
                    destination,
                    identifier,
                },
            ) => Ok(Self::Move {
                destination,
                identifier,
            }),
            (None, MoveFields::Other {}) => Err(serde::de::Error::missing_field("group")),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct UpdateMcpAccessBody {
    pub mcp_access: crate::McpAccess,
}

/// What a session asked its user for through `request_access`, `request_link`, `request_adopt` or `find_session`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccessRequestKind {
    /// Raise the session's own `mcp.access` to `level`.
    Escalate { level: crate::McpAccess },
    /// Link the session to `peer` so each reaches the other at `tree`.
    Link { peer: String },
    /// Make the session the manager of `child`.
    Adopt { child: String },
    /// Show the session the live sessions of its profile whose titles hold any of `keywords`.
    Find { keywords: Vec<String> },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct AccessRequestInfo {
    /// Changes with every request, so an answer applies only to the one the user saw.
    pub id: u64,
    #[serde(flatten)]
    pub request: AccessRequestKind,
    pub reason: String,
    pub created_at: String,
}

/// The user's answer to a pending access request. `level` lowers an accepted escalation.
#[derive(Serialize, Deserialize)]
pub struct ResolveAccessRequestBody {
    /// The `id` of the request being answered.
    pub request_id: u64,
    pub accept: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<crate::McpAccess>,
}

/// A key/value fact a plugin prompt shows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct PluginPromptDetail {
    pub label: String,
    pub value: String,
}

/// Text a plugin prompt shows in full, newlines kept.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct PluginPromptVerbatim {
    pub label: String,
    pub text: String,
}

/// A session a plugin prompt names; the client renders its title and link.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct PluginPromptSession {
    pub label: String,
    pub session_id: String,
}

/// What a plugin's MCP tool asks the session's user to allow, from inside one tool call.
/// Every text field was sanitized by the Daemon; render it as plain text.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct PluginPromptInfo {
    pub id: u64,
    pub plugin_id: String,
    pub plugin_name: String,
    /// The agent-visible tool: the server's entry key and the tool name, `<key>.<tool>`.
    pub tool: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<PluginPromptDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbatim: Option<PluginPromptVerbatim>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<PluginPromptSession>,
    pub created_at: String,
    pub expires_at: String,
}

/// The user's answer to a plugin prompt.
#[derive(Serialize, Deserialize)]
pub struct ResolvePluginPromptBody {
    pub accept: bool,
}

#[derive(Serialize, Deserialize)]
pub struct MoveSessionGroupOutcome {
    pub previous_group: String,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateDiffBaseBody {
    /// Null or an empty branch restores the inherited diff base.
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Required for a workspace; absent for a single-repo session.
    #[serde(default)]
    pub repo: Option<String>,
    /// Refuse with 409 `diff_base_superseded` unless the target's
    /// `diff_base_generation` equals this. Absent writes unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetBaseBody {
    pub profile: String,
    pub identifier: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub selected_repo: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub base_branch: Option<String>,
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
}

#[derive(Deserialize)]
pub struct SetBaseSelectionQuery {
    #[serde(default)]
    pub profile: String,
    pub identifier: String,
    pub repo: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SetBaseSelection {
    pub profile: String,
    pub session_id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub repo: Option<String>,
    pub generation: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SetBaseRefusal {
    RepoNotApplicable,
    UnknownRepo { available: Vec<String> },
    RepoRequired { available: Vec<String> },
    TargetChanged,
    GenerationMismatch { expected: u64, actual: u64 },
}

impl SetBaseRefusal {
    pub fn code(&self) -> crate::ApiErrorCode {
        match self {
            Self::RepoNotApplicable | Self::UnknownRepo { .. } | Self::RepoRequired { .. } => {
                crate::ApiErrorCode::SetBaseRepoRefused
            }
            Self::TargetChanged | Self::GenerationMismatch { .. } => {
                crate::ApiErrorCode::DiffBaseSuperseded
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct SetBaseOutcome {
    pub session_id: String,
    pub title: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub repo: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub base_branch: Option<String>,
    pub generation: u64,
}

/// Missing fields preserve overrides; null restores inherited defaults.
#[derive(Serialize, Deserialize, Default)]
pub struct UpdateNotificationsBody {
    #[serde(
        default,
        deserialize_with = "deserialize_tristate",
        skip_serializing_if = "Tristate::is_unset"
    )]
    pub notify_on_waiting: Tristate,
    #[serde(
        default,
        deserialize_with = "deserialize_tristate",
        skip_serializing_if = "Tristate::is_unset"
    )]
    pub notify_on_idle: Tristate,
    #[serde(
        default,
        deserialize_with = "deserialize_tristate",
        skip_serializing_if = "Tristate::is_unset"
    )]
    pub notify_on_error: Tristate,
}

#[derive(Serialize, Default, Copy, Clone)]
#[serde(untagged)]
pub enum Tristate {
    #[default]
    Unset,
    Clear,
    Set(bool),
}

impl Tristate {
    fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }
}

fn deserialize_tristate<'de, D>(deserializer: D) -> Result<Tristate, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<bool>::deserialize(deserializer)? {
        None => Tristate::Clear,
        Some(value) => Tristate::Set(value),
    })
}

/// ACP attachment kind shared with the composer and prompt DTOs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PromptAttachmentKind {
    Image,
    Audio,
    Resource,
}

impl PromptAttachmentKind {
    /// Stable lowercase tag, matching the serde wire form. Used by the
    /// attachment store to persist the kind as a TEXT column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Resource => "resource",
        }
    }

    /// Parse the lowercase tag written by [`Self::as_str`], for reading the kind
    /// back out of the attachment store's TEXT column. `None` on an unknown
    /// tag (a corrupt or forward-version row), so the caller can skip it.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "image" => Some(Self::Image),
            "audio" => Some(Self::Audio),
            "resource" => Some(Self::Resource),
            _ => None,
        }
    }
}

/// Where a prompt entered AoE. Self-identified HTTP provenance or a daemon-assigned
/// source, never proof that a human was present. Treat `Unknown` as untrusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptOrigin {
    Dashboard,
    Tui,
    Cli,
    Mcp,
    Plugin,
    /// AoE itself: a wake-up, continuation or other daemon-generated turn.
    Aoe,
    /// A past prompt the agent replayed while its conversation was imported or forked.
    History,
    /// Missing, forged or pre-origin data. Also catches values a newer daemon wrote.
    #[default]
    #[serde(other)]
    Unknown,
}

impl PromptOrigin {
    pub fn is_unknown(&self) -> bool {
        *self == Self::Unknown
    }

    /// Request header the dashboard, TUI and CLI identify themselves with.
    pub const HEADER: &'static str = "x-aoe-prompt-origin";

    /// The origin a client may claim over HTTP. Anything else is `Unknown`.
    pub fn from_header_value(value: Option<&str>) -> Self {
        match value {
            Some("dashboard") => Self::Dashboard,
            Some("tui") => Self::Tui,
            Some("cli") => Self::Cli,
            _ => Self::Unknown,
        }
    }

    pub fn as_header_value(self) -> Option<&'static str> {
        match self {
            Self::Dashboard => Some("dashboard"),
            Self::Tui => Some("tui"),
            Self::Cli => Some("cli"),
            _ => None,
        }
    }
}

/// Metadata only: the blob is fetched lazily from `GET /acp/attachments/{id}` so the event
/// log stays small.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PromptAttachmentRef {
    pub id: String,
    pub kind: PromptAttachmentKind,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Decoded byte length, for the UI to show a size hint without
    /// fetching the blob.
    pub size: u64,
}

/// One queued follow-up prompt, owned by the daemon so it drains with no tab open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueuedPromptEntry {
    /// Client-minted stable id, unchanged across edits. Doubles as the
    /// optimistic-echo reconcile key on the client.
    pub id: String,
    /// Server-assigned monotonic order; the queue drains by ascending `seq`.
    pub seq: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PromptAttachmentRef>,
    /// RFC3339 enqueue time, for retention and provenance. Server-stamped: the
    /// resume admission orders queue rows against the rate-limit park, so a
    /// client clock must not reach it (#4092).
    pub created_at: String,
    /// Which device enqueued it, for multi-device provenance. `None` for
    /// rows migrated from a pre-server-queue client localStorage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_device: Option<String>,
    /// Plugin that queued this through `sessions.message.send`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_plugin: Option<String>,
    /// Session that queued this over MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<String>,
    /// Where it was queued from, assigned by the daemon.
    #[serde(default, skip_serializing_if = "PromptOrigin::is_unknown")]
    pub origin: PromptOrigin,
}

/// A row returned by GET /queue, with its delivery state derived by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueuedPromptView {
    #[serde(flatten)]
    pub entry: QueuedPromptEntry,
    /// Delivery is unconfirmed. Removing this row lets the queue continue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
}

/// Ephemeral worker lifecycle; never persisted to the event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcpWorkerState {
    /// No worker for this session and no resume in flight.
    #[default]
    Absent,
    /// A spawn or attach is in progress; the UI shows the "Resuming…"
    /// banner + sidebar chip.
    Resuming,
    /// Worker is online and reachable.
    Running,
    /// A stop is in progress and the runner is not yet proven dead. The
    /// session refuses prompts and resumes until it settles.
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcpWorkerStartKind {
    FirstStart,
    Resume,
}

/// How the current worker start began; present only while the state is `resuming`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcpWorkerStart {
    pub kind: AcpWorkerStartKind,
    /// RFC 3339, fixed for one admitted start.
    pub started_at: String,
}

/// No other failover pool account is free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PoolExhausted {
    /// No eligible alternative account is configured for this session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_other_account: bool,
    /// The one that is free again first. Absent when that is not known: an
    /// account whose deadline is only an estimate, or whose login failed, has no known reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_free: Option<NextFreeAccount>,
}

/// When the daemon counts an account as free again: its last reset plus a short grace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NextFreeAccount {
    /// The account's tool name.
    pub account: String,
    /// RFC 3339.
    pub free_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextResumeUnavailableReason {
    AgentUnsupported,
    SandboxUnsupported,
    CommandUnsupported,
    ForcedFresh,
    InvalidTarget,
    ForkPending,
    PreviousFailure,
    NoTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextResumeIndeterminateReason {
    RuntimeCheckRequired,
    AgentHandshakeRequired,
}

/// Whether context survives a future lifecycle transition, not current start eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ContextResumeAvailability {
    Available,
    Indeterminate {
        reason: ContextResumeIndeterminateReason,
    },
    Unavailable {
        reason: ContextResumeUnavailableReason,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
pub struct PendingApproval {
    pub nonce: String,
    pub tool_name: String,
    pub target: String,
    pub destructive: bool,
    /// True when the options are a list of answers (`is_choice_list`), not
    /// an allow/deny vocabulary. The home dialog must not answer these by
    /// kind; the user picks from the labeled options in the structured
    /// view. Defaults false for daemons that predate the field, matching
    /// the pre-#3741 projection.
    #[serde(default)]
    pub choice: bool,
    /// The pane approval's recorded decision while the report still names the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_decision: Option<String>,
    /// Only the recorded decision may be retried.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retry: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RestoreOutcome {
    /// `warning` is set when git is left degraded at the original path.
    Restored {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    AlreadyRestored,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// One session from the daemon. Only `id` is required when decoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionResponse {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub project_path: String,
    /// Absolute host path of the session's managed artifact directory. The
    /// web transcript maps agent-emitted artifact paths under this root (or
    /// the fixed sandbox mount) to the authenticated artifact route. See #2587.
    #[serde(default)]
    pub artifact_dir: String,
    #[serde(default)]
    pub group_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_index: Option<u32>,
    #[serde(default)]
    pub tool: String,
    /// Built-in agent the session's pane heuristics follow; empty when the
    /// session has no alias of its own.
    #[serde(default)]
    pub detect_as: String,
    /// The agent the session was launched as, when it names one other than `tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// The agent's mode as its detection manifest reads it off the screen, such as Claude
    /// Code's "auto mode on". Absent when the agent has no mode line or it isn't on screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_mode: Option<String>,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub extra_args: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_reservation: Option<crate::LifecycleReservation>,
    #[serde(default)]
    pub lifecycle_generation: u64,
    /// True when the session's structured-view worker was auto-stopped for
    /// inactivity (resumable/dormant), as opposed to a deliberate Stop. Lets
    /// the dashboard render a distinct dormant dot instead of a live-idle one.
    /// A deliberate Stop keeps `status: "Stopped"` and reports `false` here.
    /// See #2250.
    #[serde(default)]
    pub dormant: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_dormant_since: Option<String>,
    #[serde(default)]
    pub pane_dead_observed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_launch_at: Option<String>,
    #[serde(default)]
    pub agent_pane: crate::PaneObservation,
    #[serde(default)]
    pub auxiliary: Vec<crate::AuxiliaryObservation>,
    #[serde(default)]
    pub yolo_mode: bool,
    #[serde(default)]
    pub created_at: String,
    pub last_accessed_at: Option<String>,
    /// Wall-clock time of the most recent transition into Idle. Used by the
    /// web dashboard to fade a freshly-stopped session's color toward neutral.
    /// Distinct from `last_accessed_at`: viewing or messaging a session bumps
    /// `last_accessed_at` but leaves `idle_entered_at` alone.
    pub idle_entered_at: Option<String>,
    /// The latest transition into Idle, kept after the session leaves Idle. Only moves forward.
    #[serde(default)]
    pub last_idle_at: Option<String>,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_evidence: Option<crate::OperationErrorEvidence>,
    /// Why the initial prompt was not typed into a terminal session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt_error: Option<String>,
    /// Machine-readable `initial_prompt_error` cause when one applies:
    /// `agent_folder_not_trusted`, `agent_folder_trust_refused`,
    /// `agent_bypass_not_accepted`, `input_line_busy`, `input_line_unreadable` or `agent_blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt_error_code: Option<String>,
    pub branch: Option<String>,
    pub main_repo_path: Option<String>,
    /// Base branch the worktree was created from when AoE managed the
    /// creation. None for sessions attached to a pre-existing branch,
    /// or those that took the repo's default branch. See #948.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_created_at: Option<String>,
    /// Per-session override for the diff base, set via the web "vs &lt;ref&gt;"
    /// picker, the TUI diff view's `b` keybind, or
    /// `aoe session set-base`. Wins over `base_branch`, the profile
    /// default, and auto-detection. See #970.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_branch_override: Option<String>,
    /// Generation of `base_branch_override`; the token for a conditional write
    /// when the session has no `workspace_repos`.
    #[serde(default)]
    pub diff_base_generation: u64,
    #[serde(default)]
    pub is_sandboxed: bool,
    /// The session's own `mcp.access` layer; `inherit` defers to its project, profile or the global setting.
    #[serde(default, skip_serializing_if = "crate::McpAccess::is_inherit")]
    pub mcp_access: crate::McpAccess,
    /// Sessions the user linked to this one for `tree` reach.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_links: Vec<String>,
    /// The request this session is waiting on the user to answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_request: Option<Box<AccessRequestInfo>>,
    /// Plugin prompts waiting on this session's user, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugin_prompts: Vec<PluginPromptInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_container_name: Option<String>,
    /// Negative so older daemon rows decode as repositories.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside_repository: bool,
    /// Whether the session uses an auto-provisioned scratch directory.
    #[serde(default)]
    pub scratch: bool,
    /// Created with its `on_create` hooks skipped, so their setup never ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_without_setup: bool,
    /// True when the agent has flagged this session as urgent via the
    /// `attention-urgent` hook (read from `/tmp/aoe-hooks-<euid>/{id}/attention.json`
    /// by `Instance::is_urgent()`). Clients count an urgent row as needing
    /// you. `is_urgent()` returns false for archived/snoozed sessions. See #1640.
    #[serde(default)]
    pub urgent: bool,
    /// RFC3339 timestamp at which the session was pinned, or omitted when
    /// not pinned. Every Client lifts a pinned row to the top of its header.
    /// The client derives a "pinned" boolean as `pinned_at != null`; no
    /// separate boolean field is exposed (the timestamp itself is the
    /// source of truth, matching `archived_at` and `snoozed_until`). See
    /// #1581.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<String>,
    /// RFC3339 timestamp at which the session was archived, or omitted
    /// when not archived. The web sidebar sinks archived workspaces into
    /// the "Snoozed & archived" collapsible section. See #1581.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    /// RFC3339 timestamp at which a snooze expires, or omitted when not
    /// snoozed. The web sidebar treats a non-null future timestamp the
    /// same as archived (sinks the workspace) and renders the remaining
    /// duration. Expired timestamps are stale-but-harmless: the
    /// `Instance::is_snoozed()` predicate returns false past the deadline,
    /// and the response simply omits the field. See #1581.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<String>,
    /// Set on an unused session, which clients mark: RFC3339 start of its count of unused days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused_since: Option<String>,
    /// RFC3339 timestamp at which a managed session was ignored, or omitted
    /// when it is not ignored. Ignore is distinct from archive, snooze, and
    /// trash: the row stays present, live, and restorable, and its
    /// `parent_session_id` names the session that manages it. Opening,
    /// attaching, or sending from a direct user action clears it; MCP routine
    /// reads leave it intact and sends refuse instead of clearing it. See
    /// #5833.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_at: Option<String>,
    /// RFC3339 timestamp at which the session itself was hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_at: Option<String>,
    /// Listed in the Hidden section, by `hidden_at` or by a hidden group above it; never set
    /// on an archived or trashed row.
    /// Placement only: status, attention, notifications and sends are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The topmost hidden group above the session, when one hides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_group: Option<String>,
    /// RFC3339 timestamp at which the session was moved to trash, or
    /// omitted when not trashed. Trashed rows are excluded from the
    /// default session list; the web client requests them with
    /// `?state=trashed` and renders a dedicated Trash section with restore
    /// and permanent-delete actions. See #2489.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trashed_at: Option<String>,
    /// Durable UUID of this trash lifecycle, changed by every restore/retrash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_lifecycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_purge_forced: Option<bool>,
    /// Unread marker, mirroring `Instance::unread`: `true` when the session
    /// needs attention (a finished turn the user hasn't engaged with, or a
    /// manual flag), omitted when read. The web sidebar paints an unread
    /// accent and offers a right-click "Mark as read/unread" toggle; gated
    /// client-side on the `session.unread_indicator` setting. See the TUI's
    /// `theme.unread`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Strictly a single-repo aoe-managed worktree (`worktree_info`). Drives
    /// the sidebar "Edit workdir name" action and the tie-workdir overlay,
    /// neither of which applies to multi-repo workspace sessions. For
    /// "is there worktree state to clean up on delete", use
    /// `has_cleanable_worktree` instead.
    #[serde(default)]
    pub has_managed_worktree: bool,
    /// Whether deleting this session has aoe-managed worktree state to remove,
    /// covering single-repo worktrees AND multi-repo workspaces. Only the
    /// delete dialog's worktree/branch checkboxes consume this; keeping it
    /// separate from `has_managed_worktree` avoids lighting up worktree-only
    /// actions (Edit workdir) for workspace sessions (#2363).
    #[serde(default)]
    pub has_cleanable_worktree: bool,
    /// Whether the session has any worktree or workspace state, managed or
    /// not. The Daemon refuses a switch onto a host-only agent for such a
    /// session, so the agent picker hides those agents on it.
    #[serde(default)]
    pub has_worktree: bool,
    /// Whether renaming this session also moves its worktree directory (the
    /// resolved `session.tie_workdir_to_name` for an aoe-managed worktree).
    /// Populated by `list_sessions` from the per-profile config; single-session
    /// responses leave it `false` and the sidebar reads the list value. #1927.
    #[serde(default)]
    pub tie_workdir_to_name: bool,
    /// Smart-rename indicator state for structured view sessions: `pending`
    /// (still default-named and eligible, will auto-name on the next prompt),
    /// `running` (a one-shot title call is in flight), or `inactive`. Populated
    /// by `list_sessions`; single-session responses leave it `inactive`. See
    /// `session::smart_rename`.
    #[serde(default)]
    pub smart_rename: crate::SmartRenameState,
    /// Whether the session still carries its auto-generated civilization name.
    /// The sidebar gates the manual "Auto-name now" action on this (it only
    /// targets a still-default session, never overwriting a chosen title), and
    /// it is a more reliable signal than `smart_rename`: a timed-out one-shot
    /// stays `pending` while an unusable-output one goes `inactive`, but both
    /// leave the name default and recoverable. Populated by `list_sessions`;
    /// single-session responses leave it `false`.
    #[serde(default)]
    pub default_name: bool,
    #[serde(default)]
    pub has_terminal: bool,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub cleanup_defaults: CleanupDefaults,
    pub remote_owner: Option<String>,
    /// Host-scoped identity for `remote_owner` ("owner@host"), so two owners
    /// of the same name on different hosts (GitHub "acme" vs GitLab "acme")
    /// stay apart, as the web owner avatar needs. `remote_owner` stays the
    /// display label. Populated the same way and on
    /// the same cadence as `remote_owner` (see the cache fill in
    /// `list_sessions`); `None` whenever `remote_owner` is `None`.
    pub remote_owner_key: Option<String>,
    /// Per-session push-notification overrides. None means the session
    /// inherits the server-wide default (`web.notify_on_*`) for that
    /// event type; Some(true)/Some(false) is an explicit toggle.
    pub notify_on_waiting: Option<bool>,
    pub notify_on_idle: Option<bool>,
    pub notify_on_error: Option<bool>,
    /// How this session is rendered: `structured` (ACP native rendering) or
    /// `terminal` (tmux-backed PTY). The web dashboard branches on this to
    /// pick the structured panels vs the terminal view.
    #[serde(default, skip_serializing_if = "crate::View::is_terminal")]
    pub view: crate::View,
    /// Whether the daemon can preserve this agent's context across a future
    /// lifecycle transition. This does not report current start eligibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_resume: Option<ContextResumeAvailability>,
    /// Ephemeral shared diagnostic and current, source-qualified recovery admission.
    #[serde(default)]
    pub recovery: Option<crate::SessionRecovery>,
    /// Live structured view worker lifecycle. `absent` for tmux sessions or
    /// structured view sessions whose worker has not been spawned/attached
    /// yet; `resuming` while the reconciler is mid-spawn or mid-attach;
    /// `running` once the supervisor holds a live worker. Drives the
    /// sidebar `Resuming…` chip and the per-session banner in the
    /// structured view. See #1088.
    #[serde(default)]
    pub acp_worker_state: AcpWorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_worker_start: Option<AcpWorkerStart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<PendingApproval>,
    /// The provider rate limit this session is parked on, read from the
    /// daemon's durable park rather than a browser-side mirror, so the
    /// sidebar badge clears when a resume lands with no tab open (#3514).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<crate::RateLimitInfo>,
    /// Whether the daemon knows this session's durable quota park state.
    /// `false` means unknown, not unparked. Omitted when not evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_known: Option<bool>,
    /// Whether `[acp] rate_limit_auto_resume` is on for this session's
    /// profile, so the rate-limit banner can say whether the park ends by
    /// itself. Set by the list handler; omitted by single-session responses,
    /// whose readers keep the value they last saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_auto_resume: Option<bool>,
    /// The pool account a failover is about to move this parked session to, so the banner can
    /// say it is switching rather than ask. Absent when the session will stay parked:
    /// failover off or already tried, or no pool account has headroom. Set by the list handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_failover_to: Option<String>,
    /// Set while this parked session has no other free pool account to go to. Absent when one is
    /// free, a failover is running, or failover is off. Set by the list handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_pool_exhausted: Option<PoolExhausted>,
    /// Messages on the daemon's queue for this session, so a client that never opened it
    /// can still show them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub queued_count: usize,
    /// What the queue is waiting on, as a prompt sent now would be told. Absent when the
    /// queue is empty or nothing holds it. Set by the list handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_reason: Option<crate::QueueReason>,
    /// True when this session's agent can run in structured view: a built-in
    /// with an ACP adapter, or a custom agent whose profile config
    /// declares a valid `agent_acp_cmd`. The web terminal view reads
    /// this to decide whether the "switch to structured view" affordance is
    /// available, replacing the hardcoded client-side tool list.
    #[serde(default)]
    pub acp_capable: bool,
    /// The session's captured ACP session id, present only once the
    /// structured-view worker has minted one. The web dashboard passes this
    /// as `fork_from` on a structured fork create and gates the "Fork" action
    /// on it together with `acp_can_fork`. Omitted when absent (terminal
    /// sessions, or structured ones whose worker has not minted an id yet).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    /// An imported session whose history arrives only once its agent loads it,
    /// so `acp_session_id` is set before the session has ever run here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub import_pending: bool,
    /// The session's resolved ACP registry key (`agent_name` when set, else
    /// `tool`), matching the `name` entries `/api/acp/agents` returns. The
    /// structured view's switch-agent modal reads this as the current-agent
    /// fallback before the first `AgentSwitched` event lands (which is the
    /// only event that populates the reduced `state.agent`), so it can gray
    /// out the running backend on a never-switched session. Omitted for
    /// sessions with no resolved agent. See #2803.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_agent: Option<String>,
    /// LLM backend the session is pinned to; absent means the host decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_provider: Option<String>,
    /// True when this session's agent can run a structured ACP `session/fork`,
    /// as reported by the Daemon. Resume-only ACP
    /// agents (e.g. `aoe-agent`) are ACP-capable yet not forkable, so the web
    /// gates "Fork" on this AND `acp_session_id` rather than on a captured id
    /// alone. Omitted (read as not-forkable) for terminal sessions, non-forkable
    /// agents, and sandboxed sessions whose sandbox doesn't hold a conversation
    /// file AoE can copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub acp_can_fork: bool,
    /// `acp.structured_view = off` for this session's profile and project: a
    /// terminal session may not switch into the structured view.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structured_view_off: bool,
    /// Whether switching this session between terminal and structured view
    /// preserves the conversation (only claude pairings share one
    /// CLI-resumable transcript). Server-owned via
    /// `agents::acp_transcript_cli_resumable` so the dashboard and TUI stop
    /// each recomputing it from `tool` + `acp_agent`. Omitted for
    /// non-preserving pairings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keeps_context: bool,
    /// The server-side profile of the agent that classifies this session's
    /// prompts and tool calls: reset and compact aliases, capability gates and card
    /// aliases. Clients read it instead of mirroring the per-agent tables.
    #[serde(default)]
    pub agent_profile: AgentProfileWire,
    /// Repos in the multi-repo workspace (empty for single-repo sessions).
    /// Each entry mirrors `WorkspaceRepo` minus paths the dashboard does
    /// not need to display.
    #[serde(default)]
    pub workspace_repos: Vec<WorkspaceRepoSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_cleanup_on_delete: Option<bool>,
    /// Non-fatal warnings surfaced by a mutation response. On create these are
    /// worktree-creation warnings (e.g. a stale fetch where the
    /// worktree was still created successfully). On rename these carry the
    /// tmux rekey warning emitted when the title was persisted durably but the
    /// live tmux session could not be renamed afterwards. Both live on the
    /// response only: the field is not persisted to the instance, so it is
    /// omitted from list/fetch responses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Latest plan snapshot summarised for the sidebar. Present only on
    /// structured view sessions whose agent has emitted a plan. See #1061.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_summary: Option<PlanSummary>,
    /// Absolute RFC3339 timestamp at which the structured view session's
    /// `ScheduleWakeup` tool will fire (i.e. the next turn is expected
    /// to start). Cleared once a `UserPromptSent` lands after the
    /// scheduling tool call; the /loop skill's self-firing emits that
    /// prompt at wake time, so a wakeup whose seq is ≤ the latest
    /// prompt has already fired. See #1091.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_wakeup_at: Option<String>,
    /// User-facing reason the agent gave when scheduling the wakeup,
    /// shown alongside the countdown chip / banner. Only set when
    /// `next_wakeup_at` is also set. See #1091.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_wakeup_reason: Option<String>,
    /// True when the structured view session has an armed `Monitor` tool
    /// (a background watch). Unlike a scheduled wakeup there is no fire
    /// time, so the sidebar shows a static "monitoring" badge rather than a
    /// countdown. Cleared once a `UserPromptSent` lands after the monitor
    /// was armed (the user took over).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub monitor_active: bool,
    /// The `description` the agent gave the `Monitor` tool, shown as the
    /// badge tooltip. Only set when `monitor_active` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_description: Option<String>,
    /// Published suggestion this Session started from, so clients can link
    /// to its associated record. Absent for other Sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<SessionSuggestion>,
    /// The structured session's newest five working subagents, oldest first, for display-only
    /// child rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentSummary>,
    /// How many subagents are working, not counting a subagent's own children; `subagents`
    /// lists the newest.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subagents_total: usize,
}

/// One subagent of a structured session.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema)]
pub struct SubagentSummary {
    pub id: String,
    pub title: String,
    /// `running` or `requires_action`.
    pub state: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema)]
pub struct PlanSummary {
    /// First non-completed step's title, truncated to ~80 chars so the
    /// sidebar row doesn't overflow.
    pub current_step_title: Option<String>,
    /// Count of `PlanEntryStatus::Done` steps.
    pub completed: u32,
    /// Total step count.
    pub total: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct WorkspaceRepoSummary {
    pub name: String,
    pub source_path: String,
    pub branch: String,
    #[serde(default)]
    pub worktree_path: String,
    #[serde(default)]
    pub main_repo_path: String,
    #[serde(default)]
    pub managed_by_aoe: bool,
    #[serde(default)]
    pub branch_preexisting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch_override: Option<String>,
    #[serde(default)]
    pub diff_base_generation: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct CleanupDefaults {
    pub delete_worktree: bool,
    pub delete_branch: bool,
    pub delete_sandbox: bool,
    /// Resolved `session.delete_to_trash`: when true, the web delete dialog
    /// defaults to "Move to Trash" with a permanent-delete disclosure;
    /// when false it goes straight to permanent delete. See #2489.
    pub delete_to_trash: bool,
}

/// Published session rows and their workspace order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct SessionsEnvelope {
    pub sessions: Vec<SessionResponse>,
    #[serde(default)]
    pub workspace_ordering: Vec<String>,
    /// Repository paths in the shared Custom order of the Repository headers.
    #[serde(default)]
    pub repository_order: Vec<String>,
    /// The grouping and sort every Client shows.
    #[serde(default)]
    pub sidebar_view: crate::SidebarView,
    /// Each profile's Group paths in the Custom order of its Group headers.
    #[serde(default)]
    pub group_order: std::collections::BTreeMap<String, Vec<String>>,
    /// Each profile's hidden Groups with no hidden Group above them, empty ones included.
    #[serde(default)]
    pub hidden_groups: std::collections::BTreeMap<String, Vec<String>>,
    /// Trashed rows in the whole snapshot, whatever the scope filtered out.
    #[serde(default)]
    pub trashed_count: usize,
    /// Some stored Sessions may be missing, because a read failed. A missing row is then not a deleted one.
    #[serde(default)]
    pub incomplete: bool,
}

/// `GET /api/sessions/{id}/surfaces`: what a Session's runtime can serve each Client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSurfaces {
    pub runtime: SurfaceRuntime,
    /// Absent on a worker runtime, whose agent is a piped adapter with no terminal.
    pub terminal: Option<TerminalSurface>,
    pub structured: StructuredSurface,
}

/// Which process owns the agent: a tmux pane or a detached ACP worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceRuntime {
    Pane,
    Worker,
}

/// What the terminal surface carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSurface {
    pub keys: bool,
    pub live_send: String,
    pub attachment: String,
}

/// What the structured surface carries. Each capability is `worker` or `plugin` where the
/// Daemon carries it, `control` for a worker's approvals, and `none` where nothing does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredSurface {
    pub transcript: String,
    pub prompt: String,
    pub plan: String,
    pub approvals: String,
    pub keys: bool,
}

/// The companion extension one active plugin offers a tool, as the Daemon answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentExtensionOffer {
    pub plugin_id: String,
    pub plugin_version: String,
    pub tool: String,
    pub display_name: String,
    /// Absolute host paths AoE would write, in declaration order.
    pub targets: Vec<String>,
    /// True when AoE installed an earlier version and offers to replace it.
    pub is_update: bool,
}

/// Body of `GET /api/plugins/agent-extensions/offer`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentExtensionOfferResponse {
    pub offer: Option<AgentExtensionOffer>,
}

/// Query params for `GET /api/plugins/agent-extensions/offer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentExtensionOfferQuery {
    /// Empty when the Daemon should resolve the agent the Session will launch.
    pub tool: String,
    pub profile: String,
    #[serde(default)]
    pub path: String,
    /// Omitted when the Daemon should resolve the Session's sandbox setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// The agent a fork inherits from its source, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_tool: Option<String>,
}

/// What the user answered for an offered companion extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentExtensionAction {
    Install,
    Skip,
}

/// Body of `POST /api/plugins/agent-extensions/decision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentExtensionDecision {
    pub plugin_id: String,
    pub plugin_version: String,
    pub tool: String,
    pub profile: String,
    #[serde(default)]
    pub path: String,
    /// The targets the user saw; a mismatch is refused.
    #[serde(default)]
    pub targets: Vec<String>,
    pub action: AgentExtensionAction,
}

/// Query params for `GET /api/sessions`. `state` shares its vocabulary with
/// the CLI's `aoe list --state` via [`crate::SessionScope`] so a
/// future third caller cannot drift.
#[derive(Serialize, Deserialize)]
pub struct ListSessionsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<SessionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_rows_and_envelope_decode_from_minimal_payloads() {
        // An older daemon that predates a field must not fail the parse and
        // blank a client's whole list; only `id` is load-bearing.
        let row: SessionResponse = serde_json::from_str(r#"{"id":"a"}"#).unwrap();
        assert_eq!(row.id, "a");
        assert_eq!(row.status, "");
        assert_eq!(row.view, crate::View::Terminal);
        assert_eq!(row.acp_worker_state, AcpWorkerState::Absent);
        assert_eq!(row.acp_worker_start, None);
        assert_eq!(row.agent_mode, None);
        let json = serde_json::to_string(&row).unwrap();
        assert!(!json.contains("acp_worker_start"));
        assert!(!json.contains("agent_mode"));
        assert!(!row.cleanup_defaults.delete_to_trash);
        assert!(row.workspace_repos.is_empty());
        assert_eq!(row.context_resume, None);

        assert!(serde_json::from_str::<SessionResponse>(r#"{"title":"no id"}"#).is_err());

        let envelope: SessionsEnvelope =
            serde_json::from_str(r#"{"sessions":[{"id":"a"}]}"#).unwrap();
        assert_eq!(envelope.sessions.len(), 1);
        assert!(envelope.workspace_ordering.is_empty());
    }
}
