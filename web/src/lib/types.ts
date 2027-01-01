import type { OperationErrorEvidence, RateLimitInfo } from "./acpTypes";
import type { AgentProfile } from "./agentProfile";
import type { SchemaSettings } from "./generated/settingsKeys";

/** No other failover pool account is free. `next_free` is absent when no reset is known. */
export interface PoolExhausted {
  next_free?: { account: string; free_at: string };
}

export interface AuxiliaryObservation {
  target: { kind: "host"; index: number } | { kind: "container"; index: number } | { kind: "tool"; tool_name: string };
  state: "absent" | "alive" | "dead" | "unknown";
  tmux_session?: string | null;
}

/** Mirrors `AgentLifecycle` in src/agents.rs. */
export type AgentLifecycleInfo =
  | { state: "active" }
  | {
      state: "deprecated";
      since: string;
      note: string;
      replacement: string | null;
    };

/** Mirrors `PendingApproval` in aoe-daemon-client: what a Session row says is pending. */
export interface PendingApprovalSummary {
  nonce: string;
  tool_name: string;
  /** The tool call or action, as the Daemon summarized it. */
  target: string;
  destructive: boolean;
  /** The options are answers rather than allow and deny, so a card must not answer them. */
  choice: boolean;
  /** The accepted decision when the pane could not be woken; absent otherwise. */
  accepted_decision?: "Allow" | "AllowAlways" | "Deny";
  /** True when only the accepted decision may be retried to wake the pane. */
  retry?: boolean;
}

/** Published suggestion that started a Session, with its provider's display name. */
export interface SessionSuggestion {
  provider_id: string;
  /** The provider's manifest name; `provider_id` when the provider is gone. */
  provider_name?: string;
  id: string;
  profile?: string | null;
  source_url?: string | null;
}

export interface SessionResponse {
  id: string;
  idempotency_key?: string | null;
  /** Suggestion this Session was started from, when any. */
  suggestion?: SessionSuggestion | null;
  parent_session_id?: string | null;
  title: string;
  project_path: string;
  /** Host path of the session's managed artifact directory. */
  artifact_dir: string;
  group_path: string;
  sort_index?: number | null;
  tool: string;
  /** The agent's mode as its mode line shows it, such as "auto mode on"; absent when no mode line is read. */
  agent_mode?: string;
  status: SessionStatus;
  /** Worker auto-stopped for inactivity (resumable), unlike a deliberate Stop. */
  dormant: boolean;
  lifecycle_generation: number;
  lifecycle_reservation?: {
    op: "launch" | "capture" | "stop" | "purge" | "restore" | "trash";
    generation: number;
    at: string;
  } | null;
  yolo_mode: boolean;
  created_at: string;
  last_accessed_at: string | null;
  /** Last transition into Idle; unlike `last_accessed_at`, viewing does not bump it. */
  idle_entered_at: string | null;
  /** Latest transition into Idle, kept after leaving Idle; only moves forward. */
  last_idle_at?: string | null;
  last_error: string | null;
  last_error_evidence?: OperationErrorEvidence | null;
  /** Set while an old sandbox container is left on another address: where it is and how to go back to it. */
  left_container?: string | null;
  /** How many times a start left a container behind: a new number is a new `left_container`. */
  left_container_count?: number;
  /** Why the initial prompt was not typed into this terminal session. */
  initial_prompt_error?: string | null;
  /** `agent_folder_not_trusted`, `agent_folder_trust_refused`, `agent_bypass_not_accepted`, or absent for other
   *  causes. */
  initial_prompt_error_code?: string | null;
  branch: string | null;
  main_repo_path: string | null;
  /** Base branch of an AoE-created worktree; null for pre-existing or default branches. */
  base_branch?: string | null;
  /** Per-session diff base override. */
  base_branch_override?: string | null;
  /** Token for a conditional diff-base write when `workspace_repos` is empty. */
  diff_base_generation?: number;
  is_sandboxed: boolean;
  /** The Session's own aoe tools reach; absent means it inherits from its project, profile or the global setting. */
  mcp_access?: Exclude<McpAccessChoice, "inherit">;
  /** Sessions the user linked to this one, so its `tree` reach covers them without a shared parent. */
  mcp_links?: string[];
  /** What this Session asked its user for and still waits on. */
  access_request?: AccessRequest;
  /** What plugin tools asked this Session's user to allow, oldest first. */
  plugin_prompts?: PluginPrompt[];
  /** The Working directory is not a Repository, so Diff does not auto-open. */
  outside_repository?: boolean;
  /** Created with its `on_create` hooks skipped, so their setup never ran. */
  created_without_setup?: boolean;
  /** True when the session was created in scratch mode (`aoe add
   *  --scratch` or the wizard toggle). The `project_path` points
   *  at an auto-provisioned directory under `<app_dir>/scratch/<id>/`,
   *  and the deletion path removes it (unless the user opts in to
   *  keeping the directory). The wizard's Recent-projects list filters
   *  scratch sessions out. */
  scratch: boolean;
  urgent?: boolean;
  /** Pin time; `pinned_at != null` is the pinned state, which every Client honors. */
  pinned_at?: string | null;
  archived_at?: string | null;
  /** Ignored because another session manages it; distinct from archive and trash. */
  ignored_at?: string | null;
  /** When the Session itself was hidden. */
  hidden_at?: string | null;
  /** Listed in the Hidden section, by `hidden_at` or by `hidden_group`; such a Session needs you nowhere and stays quiet. */
  hidden?: boolean;
  /** The topmost hidden Group above the Session, which hides it with the Group. */
  hidden_group?: string | null;
  /** Null once the snooze expires, so any non-null value is an active snooze. */
  snoozed_until?: string | null;
  /** Set on a Session the Daemon marks as unused: when its count of unused days started. */
  unused_since?: string;
  trashed_at?: string | null;
  trash_lifecycle_id?: string | null;
  /** Needs attention (unreviewed finished turn or manual flag). */
  unread?: boolean;
  has_managed_worktree: boolean;
  /** Delete has managed worktree state to clean up (single-repo or workspace). */
  has_cleanable_worktree?: boolean;
  /** Any worktree or workspace, managed or not; host-only agents cannot run there. */
  has_worktree?: boolean;
  /** Renaming also moves the worktree directory. */
  tie_workdir_to_name?: boolean;
  has_terminal: boolean;
  agent_launch_at?: string;
  /** The Daemon's latest look at the Session's paired shells and tool panes. */
  auxiliary?: AuxiliaryObservation[];
  profile: string;
  cleanup_defaults: CleanupDefaults;
  remote_owner: string | null;
  /** "owner@host", so same-named owners on different hosts never merge; null when `remote_owner` is null. */
  remote_owner_key: string | null;
  /** null inherits the server default. */
  notify_on_waiting: boolean | null;
  notify_on_idle: boolean | null;
  notify_on_error: boolean | null;
  view?: "structured" | "terminal";
  /**
   * Approvals the Daemon published for this Session: a running worker's, or a pane
   * Session's plugin approval, which `POST /api/sessions/{id}/acp/approvals/{nonce}`
   * answers through the plugin.
   */
  pending_approvals?: PendingApprovalSummary[];
  acp_worker_state?: AcpWorkerState;
  /** How the worker is coming up; present only while `acp_worker_state` is `resuming`. */
  acp_worker_start?: { kind: "first_start" | "resume"; started_at: string };
  /** The provider rate limit the daemon has this session parked on. */
  rate_limit?: RateLimitInfo;
  rate_limit_auto_resume?: boolean;
  /** Account tool name the daemon is about to fail this parked session over to; absent when none. */
  rate_limit_failover_to?: string;
  /** Set while no other pool account is free. */
  rate_limit_pool_exhausted?: PoolExhausted;
  /** Messages on the Daemon's queue; absent when none. */
  queued_count?: number;
  /** What the Daemon's queue waits on, as a prompt sent now would be told. Only the list sets it. */
  queue_reason?: QueueReasonWire;
  smart_rename?: "inactive" | "pending" | "running";
  /** Still carries its auto-generated name (more reliable than `smart_rename`). */
  default_name?: boolean;
  acp_capable?: boolean;
  /** Captured ACP session id; required for a structured fork. */
  acp_session_id?: string;
  /** An import whose history arrives once its Agent loads it; its `acp_session_id` is set from creation. */
  import_pending?: boolean;
  /** Resolved ACP registry key, used as the current agent before any `AgentSwitched`. */
  acp_agent?: string;
  /** Pinned LLM backend ("api" | "bedrock" | "vertex"); absent means the host decides. */
  acp_provider?: string;
  /** Providers a switch accepts, resolved for this Session's agent and project; absent when none. */
  acp_providers?: AgentProviderInfo[];
  /** Switching views preserves the conversation (server-computed). */
  keeps_context?: boolean;
  /** The agent's capabilities and classifier data; absent from an older daemon. */
  agent_profile?: AgentProfile;
  /** The agent implements ACP `session/fork` (resume-only agents do not) and, for a sandboxed session, AoE can copy its conversation. */
  acp_can_fork?: boolean;
  /** `acp.structured_view = off` for this session: a terminal session cannot switch to structured. */
  structured_view_off?: boolean;
  workspace_repos: WorkspaceRepoSummary[];
  /** Non-fatal notes: on create, rename, trash and restore responses. */
  warnings?: string[];
  plan_summary?: PlanSummary;
  /** When the agent's pending `ScheduleWakeup` fires. */
  next_wakeup_at?: string;
  next_wakeup_reason?: string;
  monitor_active?: boolean;
  monitor_description?: string;
  /** The structured Session's newest five working subagents, oldest first; absent when none. */
  subagents?: SubagentSummary[];
  /** How many subagents are working; `subagents` lists the newest. */
  subagents_total?: number;
  /** One-line explanation when a lifecycle action took a non-default path,
   *  e.g. a start that fell back to a fresh conversation because the stored
   *  one could not be resumed. Present only on the start/ensure responses
   *  that carry it; absent on regular session fetches. */
  message?: string;
}

export interface SubagentSummary {
  id: string;
  title: string;
  state: "running" | "requires_action";
}

export interface PlanSummary {
  /** First non-completed step's title, truncated server-side. */
  current_step_title: string | null;
  completed: number;
  total: number;
}

export interface WorkspaceRepoSummary {
  name: string;
  source_path: string;
  branch: string;
  base_branch_override?: string | null;
  diff_base_generation?: number;
}

export interface CleanupDefaults {
  delete_worktree: boolean;
  delete_branch: boolean;
  delete_sandbox: boolean;
  delete_to_trash: boolean;
}

export type SessionStatus =
  | "Running"
  | "Waiting"
  | "Idle"
  | "Error"
  | "Starting"
  | "Stopped"
  | "Unknown"
  | "Deleting"
  | "Creating";

export interface ResizeMessage {
  type: "resize";
  cols: number;
  rows: number;
}

export interface ActivateMessage {
  type: "activate";
}

/** Explicit size-lock take-over; `activate` also fires on mount and must not steal the lock. */
export interface ClaimMessage {
  type: "claim";
}

/** SIGSTOP the pane's foreground process while mobile reads scrollback. */
export interface PauseOutputMessage {
  type: "pause_output";
}

export interface ResumeOutputMessage {
  type: "resume_output";
}

export interface PrimaryStatusMessage {
  type: "primary_status";
  is_primary: boolean;
}

/** Latency probe for `?debug=terminal-timing`; never touches the PTY. */
export interface TimingPingMessage {
  type: "timing_ping";
  seq: number;
  client_t: number;
}

/** `server_busy_us` lets the client subtract server time without clock sync. */
export interface TimingPongMessage {
  type: "timing_pong";
  seq: number;
  client_t: number;
  server_busy_us: number;
}

export interface RichDiffFile {
  path: string;
  old_path: string | null;
  status: "added" | "modified" | "deleted" | "renamed" | "copied" | "untracked" | "conflicted" | "unchanged";
  additions: number;
  deletions: number;
  /** Omitted for single-repo sessions. */
  repo_name?: string;
  /** Size and mtime of the working file; omitted when it is missing. */
  content_token?: string;
  /** Blob id of the comparison base; omitted for added files. */
  base_token?: string;
}

export interface RepoBase {
  /** Omitted for single-repo sessions. */
  repo_name?: string;
  /** Absent when `outside_repository`. */
  base_branch?: string;
  /** The Working directory is not a Repository, so there is nothing to diff. */
  outside_repository?: boolean;
  /** Worktree path this repo's diff was computed in. */
  repo_path: string;
  base_override?: string;
}

export interface RichDiffFilesResponse {
  files: RichDiffFile[];
  /** One entry per repo; workspace members can have different defaults. */
  per_repo_bases: RepoBase[];
  warning: string | null;
}

export interface RichDiffLine {
  type: "add" | "delete" | "equal";
  old_line_num: number | null;
  new_line_num: number | null;
  content: string;
}

export interface RichDiffHunk {
  old_start: number;
  old_lines: number;
  new_start: number;
  new_lines: number;
  lines: RichDiffLine[];
}

export interface RichFileContentsResponse {
  file: RichDiffFile;
  old_content: string;
  new_content: string;
  /** Server-computed unified diff; empty for binary files. */
  patch: string;
  is_binary: boolean;
  /** Too large to send inline; contents are empty. */
  truncated: boolean;
}

export type WorkspaceStatus = "active" | "idle";

export interface RepoGroup {
  id: string;
  repoPath: string;
  displayName: string;
  remoteOwner: string | null;
  /** "owner@host"; null when `remoteOwner` is null. */
  remoteOwnerKey: string | null;
  workspaces: Workspace[];
  status: WorkspaceStatus;
  collapsed: boolean;
  /** Registry entries for this repo path; several when registered in multiple scopes. Entries without workspaces make a pinned-but-empty project. */
  registeredProjects: ProjectInfo[];
}

export interface Workspace {
  id: string;
  branch: string | null;
  projectPath: string;
  displayName: string;
  agents: string[];
  primaryAgent: string;
  status: WorkspaceStatus;
  sessions: SessionResponse[];
}

export interface AgentUnavailable {
  plugin_id: string;
  install_hint: string;
}

export interface AgentInfo {
  name: string;
  /** How copy names the agent; the registry id for custom agents. */
  display_name: string;
  kind: "builtin" | "custom" | "plugin";
  binary: string;
  host_only: boolean;
  /** Always runs in Yolo mode in a terminal session, so the wizard locks the switch on. */
  always_yolo?: boolean;
  /** The same for a structured session, which can run a custom agent's own adapter instead. */
  acp_always_yolo?: boolean;
  installed: boolean;
  install_hint: string;
  /** A dev plugin's agent the remote Daemon keeps inactive; `install_hint` says why. Never selectable. */
  held_by_remote?: boolean;
  /** A featured plugin provides this agent and is not installed. Never selectable. */
  unavailable?: AgentUnavailable;
  /** The agent a new session launches when none is named, set only when it is selectable; the wizard preselects it. */
  default?: boolean;
  /** Has a one-shot mode for smart rename. Always false for custom agents. */
  oneshot_capable?: boolean;
  acp_capable: boolean;
  /** The ACP adapter resolves on the host now; `on_create`/`on_launch` hooks don't count. Import and usage-limit alternatives need this. */
  acp_installed: boolean;
  /** A non-sandboxed structured create will accept this agent, in the requested profile and project
   *  (`path`, or `scratch`), counting their config and hooks. Without a project only the profile's count. */
  acp_create_ready?: boolean;
  /** Allowed by `[acp] allowed_agents`; `acp_capable` stays the intrinsic fact. Absent means permitted. */
  acp_allowed?: boolean;
  /** Built-in ACP launch command after `${aoe_data_dir}` substitution; absent for custom agents. */
  acp_command?: string;
  acp_args?: string[];
  /** Omitted for Active agents. Mirrors `AgentLifecycle` in src/agents.rs. */
  lifecycle?: AgentLifecycleInfo;
  /** Installs the missing ACP adapter, when known. */
  acp_install_command?: string;
  /** LLM backends a structured Session of this agent can switch between; absent when it declares none. */
  providers?: AgentProviderInfo[];
  /** A plugin agent's ACP id and aliases, which share its `providers`. */
  acp_names?: string[];
}

/** A provider an agent declares, without its routing env, keys or mounts. */
export interface AgentProviderInfo {
  id: string;
  label: string;
  description?: string;
}

export interface ProfileInfo {
  name: string;
  is_default: boolean;
  description?: string;
}

/** Mirrors Rust HooksConfigOverride: undefined inherits, any array (even empty) overrides. Read-only on the dashboard. */
export interface HooksOverride {
  on_create?: string[];
  on_launch?: string[];
  on_destroy?: string[];
}

/** Serialized ProfileConfig; only the fields the dashboard reads are typed. */
export type ProfileSettingsResponse = SchemaSettings & {
  description?: string | null;
  hooks?: HooksOverride;
};

export interface DirEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_git_repo: boolean;
}

export interface BrowseResponse {
  entries: DirEntry[];
  has_more: boolean;
}

export interface GroupInfo {
  path: string;
  /** Sessions directly in this group, not in its children. */
  session_count: number;
  archived?: boolean;
}

/** How far a Session's `aoe` tools reach; `inherit` defers to the next layer up. */
export type McpAccessChoice = "inherit" | "tree" | "profile" | "full";

/** A Session's open ask: a wider aoe tools reach, a link to a Session outside its reach, adopting one as a child, or searching for one by title. */
export type AccessRequest = { id: number; reason: string; created_at: string } & (
  | { kind: "escalate"; level: Exclude<McpAccessChoice, "inherit"> }
  | { kind: "link"; peer: string }
  | { kind: "adopt"; child: string }
  | { kind: "find"; keywords: string[] }
);

/** A plugin tool's ask from inside one tool call. Every text field is plugin text the Daemon
 *  sanitized; render it as plain text only. */
export interface PluginPrompt {
  id: number;
  plugin_id: string;
  plugin_name: string;
  tool: string;
  title: string;
  summary?: string;
  details?: { label: string; value: string }[];
  verbatim?: { label: string; text: string };
  sessions?: { label: string; session_id: string }[];
  created_at: string;
  expires_at: string;
}

export interface ProjectOverrides {
  worktree_enabled?: boolean;
  smart_rename?: boolean;
  sandbox_enabled?: boolean;
  /** The agent new sessions in this project start on, over `session.default_tool`. */
  default_tool?: string;
  /** How far the `aoe` tools of a Session started in this project reach. Absent inherits. */
  mcp_access?: Exclude<McpAccessChoice, "inherit">;
  /** Values of plugin settings declared `per_project`, by plugin id then setting key. */
  plugin_settings?: Record<string, Record<string, unknown>>;
  mcp_toggles?: Record<string, boolean>;
}

export interface ProjectInfo {
  name: string;
  path: string;
  scope: "global" | "profile";
  default_base_branch?: string;
  /** Absent keys inherit the configured default. */
  overrides?: ProjectOverrides;
  /** Shown as a sessionless sidebar header. */
  pinned: boolean;
}

export interface DockerStatusResponse {
  /** Whether the runtime's command is there; null when the check could not tell, absent from an older Daemon. */
  installed?: boolean | null;
  available: boolean;
  runtime: string | null;
  /** The configured runtime's display name ("Apple Container"), also when it is down. */
  runtime_name?: string | null;
}

export interface CreationTrustFingerprint {
  project_path: string;
  base_hooks_hash: string;
  hooks_hash: string | null;
  mcp_hash: string | null;
}

/** A companion extension one active plugin offers for the agent it claims. */
export interface AgentExtensionOffer {
  plugin_id: string;
  plugin_version: string;
  tool: string;
  display_name: string;
  /** Absolute paths AoE writes on the Daemon host, in declaration order. */
  targets: string[];
  /** AoE installed an earlier version and offers to replace it. */
  is_update: boolean;
}

export type AgentExtensionAction = "install" | "skip";

/** The user's answer for one offered companion extension. */
export interface AgentExtensionDecision {
  plugin_id: string;
  plugin_version: string;
  tool: string;
  profile: string;
  path: string;
  /** The targets the user saw; a mismatch is refused. */
  targets: string[];
  action: AgentExtensionAction;
}

export interface CreateSessionRequest {
  title?: string;
  path: string;
  tool: string;
  group?: string;
  yolo_mode?: boolean;
  /** How far the new Session's aoe tools reach; omitted to inherit. Needs a recent passphrase. */
  mcp_access?: Exclude<McpAccessChoice, "inherit">;
  /** Worktree mode without an explicit branch; the server derives it from the title. */
  worktree_enabled?: boolean;
  worktree_branch?: string;
  create_new_branch?: boolean;
  /** Start in a workspace directory even with no `extra_repo_paths`. Requires worktree mode. */
  workspace?: boolean;
  /** Only honored when `create_new_branch` is true; empty means repo default. */
  base_branch?: string;
  sandbox?: boolean;
  extra_args?: string;
  sandbox_image?: string;
  extra_env?: string[];
  /** Host-only env for `host_hooks.before_start`; sandbox only, never enters the container. */
  hook_env?: string[];
  extra_repo_paths?: string[];
  /** Per-repo base (`repo` is a directory name or path); outranks `base_branch`. */
  repo_bases?: { repo: string; base_branch: string }[];
  command_override?: string;
  custom_instruction?: string;
  /** Typed into the agent as its first turn once it is ready. */
  initial_prompt?: string;
  /** Untrusted source text; the server composes it into the prompt. Omitted when empty. */
  issue_text?: string;
  /** Links the new Session to the suggestion it starts from; omitted by "Start another". */
  suggestion?: { provider_id: string; id: string };
  profile?: string;
  view?: "structured" | "terminal";
  agent_model?: string;
  agent_effort?: string;
  acp_effort?: string;
  /** Server provisions a scratch directory and ignores `path`; exclusive with worktrees and extra repos. */
  scratch?: boolean;
  /** Approve repo lifecycle hooks, like CLI `--trust-hooks`. */
  trust_hooks?: boolean;
  /** Fingerprint of the exact hook/MCP configuration reviewed before approval. */
  trust_review?: CreationTrustFingerprint;
  /** Skip every `on_create` hook; the session is tagged `created_without_setup` when there were any. */
  skip_on_create?: boolean;
  /** Force-pull the Sandbox image before the create; needs `sandbox`. */
  pull_latest_image?: boolean;
  /** Claude Code session id to import; `path` must be its original cwd. */
  import_acp_session_id?: string;
  /** Agent or ACP session id to fork from. */
  fork_from?: string;
  /** A retry with the same key returns the session the first attempt created;
   *  also keys `fetchCreateProgress`. */
  idempotency_key?: string;
  /** On a retry only: the daemon run the first attempt went to (`create_boot_id`). */
  retry_origin?: string;
}

export type CreateStage = "preparing" | "pulling_image" | "starting_container" | "running_hooks" | "starting";

export interface CreateProgress {
  stage: CreateStage;
  /** The `on_create` command currently running. */
  hook: string | null;
  output: string[];
  /** Set once the Session exists, so it can be opened while the create runs. */
  session_id?: string;
}

/** A create the server refused, in the credential-free terms it sends to any client. */
export interface CreateFailure {
  code: string;
  message: string;
  /** Unknown for a refusal made before the create started. */
  stage: CreateStage | null;
  /** Finds the failure's line in the Daemon log; null when the server sent none. */
  reference: string | null;
}

export interface ImportableSession {
  session_id: string;
  cwd: string;
  title: string | null;
  updated_at: string | null;
  cwd_exists: boolean;
}

export type AcpWorkerState = "absent" | "resuming" | "running" | "stopping";

/** Why a session's server queue is waiting (the Daemon's `QueueReason`). */
export type QueueReasonWire = "turn_active" | "cancelling" | "compacting" | "worker_down" | "integration_lost";

// Settings schema mirrors `crate::session::config::settings_schema` (`GET /api/settings/schema`).

/** `value` is written to disk; `label` is shown; `description` says what the option does. */
export interface SettingsSelectOption {
  value: string;
  label: string;
  description?: string;
}

/** What a number setting is stored in. */
export type NumberUnit =
  | "seconds"
  | "minutes"
  | "mib"
  | "percent"
  | "columns"
  | "rows"
  | "events"
  | "tasks"
  | "sessions"
  | "files"
  | "lines";

/** What a stored 0 means when it is not an amount. */
export type ZeroMeaning = "off" | "unlimited" | "forever" | "default";

export type SettingsWidget =
  | { kind: "toggle" }
  | { kind: "text"; multiline?: boolean; mono?: boolean }
  | { kind: "optional_text"; mono?: boolean }
  | {
      kind: "number";
      min?: number;
      max?: number;
      unit?: NumberUnit;
      zero?: ZeroMeaning;
      /** What leaving `zero` fills in, in the stored unit; unset uses the default. */
      on_default?: number;
    }
  | { kind: "slider"; min: number; max: number; step: number }
  | { kind: "select"; options: SettingsSelectOption[] }
  | { kind: "list" }
  | { kind: "dynamic_select"; source: SettingsOptionSource; depends_on?: string[] }
  | {
      kind: "object_list";
      id_field: string;
      fields: SettingsObjectField[];
      min_items?: number;
      max_items?: number;
    }
  | { kind: "cron" }
  /** Bespoke widget keyed by `id`. */
  | { kind: "custom"; id: string };

export type SettingsOptionSource = "acp_agents" | "acp_models" | "acp_modes" | "projects" | "groups";

export type SettingsObjectFieldWidget =
  | { kind: "toggle" }
  | { kind: "text"; multiline?: boolean; mono?: boolean }
  | { kind: "number"; min?: number; max?: number }
  | { kind: "select"; options: SettingsSelectOption[] }
  | { kind: "dynamic_select"; source: SettingsOptionSource; depends_on?: string[] }
  | { kind: "dynamic_multi_select"; source: SettingsOptionSource; depends_on?: string[] }
  | { kind: "cron" }
  | { kind: "list" };

export interface SettingsObjectField {
  field: string;
  label: string;
  description?: string;
  required?: boolean;
  widget: SettingsObjectFieldWidget;
  validation: SettingsValidation;
  default?: unknown;
}

/** `local_only` fields are rejected by the server PATCH. */
export type SettingsWebWritePolicy =
  | { policy: "allow" }
  | { policy: "requires_elevation"; reason: string }
  | { policy: "local_only"; reason: string };

/** Server-enforced; widget min/max is advisory. */
export type SettingsValidation =
  | { rule: "none" }
  | { rule: "bool" }
  | { rule: "str" }
  | { rule: "str_list" }
  | { rule: "string_set" }
  | { rule: "range_u64"; min: number; max?: number }
  | { rule: "range_i64"; min?: number; max?: number }
  | { rule: "one_of"; options: string[] }
  | { rule: "non_empty_string" }
  | { rule: "memory_limit" }
  | { rule: "volume_list" }
  | { rule: "env_list" }
  | { rule: "port_mapping_list" }
  | { rule: "server_list" }
  | { rule: "volume_ignore_list" }
  | { rule: "capability_list" }
  | { rule: "security_opt_list" }
  | { rule: "network" }
  | { rule: "systemd_slice" }
  | { rule: "cron" }
  | {
      rule: "object_list";
      id_field: string;
      fields: SettingsObjectField[];
      min_items?: number;
      max_items?: number;
    };

export type Platform = "macos" | "linux";

/** The dotted `${section}.${field}` is its stable id. */
export interface SettingsFieldDescriptor {
  section: string;
  field: string;
  category: string;
  label: string;
  description: string;
  widget: SettingsWidget;
  web_write: SettingsWebWritePolicy;
  /** `false` means global-only. */
  profile_overridable: boolean;
  validation: SettingsValidation;
  advanced: boolean;
  /** One plain line for users; absent on fields without one and on plugin fields. */
  summary?: string;
  /** Read only by the TUI; folded apart from the dashboard's own settings. */
  tui_only?: boolean;
  /** Read only by the dashboard; sent only when set. */
  web_only?: boolean;
  /** Read once when an AoE process starts; sent only when set. */
  restart?: boolean;
  /** The OSes it works on; sent only when it doesn't work on all. */
  platforms?: Platform[];
  /** Dashboard tab id overriding the section's tab; sent only when set. */
  web_tab?: string;
  /** The value when unset: the manifest default for plugin fields, the `Default` value for core fields. */
  default?: unknown;
  /** Plugin field that can also be set per registered project. */
  per_project?: boolean;
}

export interface SuggestionSource {
  criterion: string;
  label: string;
  description: string;
  enabled: boolean;
  /** Placeholder names every item of this criterion carries. */
  variables: string[];
  /** Set when open items of this kind start on their own: at most `cap` per refresh, and `in_flight` running at once in any one Project. */
  auto_start?: { cap: number; in_flight: number } | null;
}

/** How a kind starts a Session. `prompt` is a template with `{variables}` filled from each item; null uses the plugin's own prompt. */
export interface SuggestionPreset {
  agent: string;
  view: "structured" | "terminal";
  worktree: boolean;
  sandbox: boolean;
  yolo: boolean;
  prompt: string | null;
}

export interface SuggestionPresetEntry {
  provider_id: string;
  criterion: string;
  preset: SuggestionPreset;
  customized: boolean;
  defaults: SuggestionPreset;
}

/** One setup check a provider reports. `detail` and `fix` are provider text and untrusted. */
export interface SuggestionSetupCheck {
  id: string;
  label: string;
  status: "ok" | "warn" | "fail";
  detail: string;
  fix: string;
}

export interface SuggestionProvider {
  id: string;
  name: string;
  status: "pending" | "ok" | "error";
  error?: string;
  enabled: boolean;
  /** Unix seconds of the last report; absent before the first one. */
  updated_at?: number;
  /** The provider runs an agent itself, which spends the user's agent usage. */
  uses_agent?: boolean;
  /** Present with an error: the plugin's own one-step fix. */
  fix?: { label: string };
  /** A refresh the host requested is unanswered. */
  refreshing?: boolean;
  sources: SuggestionSource[];
  checks?: SuggestionSetupCheck[];
}

/** The oldest live Session started from a suggestion. */
export interface StartedSession {
  id: string;
  title: string;
  status: SessionStatus;
  archived: boolean;
  created_at: string;
  /** How the link was claimed: one-click Start or Start with changes. Older links read as "wizard". */
  started_via?: "start" | "wizard";
  /** The exact prompt a one-click Start sent; null for a wizard Session or an older link. */
  initial_prompt?: string | null;
  /** From the live sessions poll, not the snapshot. */
  initial_prompt_error?: string | null;
  initial_prompt_error_code?: string | null;
}

export interface SuggestionPrefs {
  homepage: boolean;
  sidebar: boolean;
  refresh_minutes: number;
  /** Rows show each item's `source_ref`. */
  show_source_ref: boolean;
  /** Every provider id, in the order the user set. */
  provider_order: string[];
}

export interface SuggestionMapping {
  provider_id: string;
  mapping_key: string;
  /** Registered Project paths; the first is primary. */
  projects: string[];
}

/** A registered Project a mapping may name, with the `owner/repo` of its git `origin`. */
export interface SuggestionProject {
  name: string;
  path: string;
  origin: string | null;
}

/** `preview`, `reason` and `author` are provider text and untrusted; only `draft` seeds a prompt. */
export interface SuggestionItem {
  id: string;
  provider_id: string;
  title: string;
  reason: string;
  source_url: string;
  source_ref: string;
  preview: string;
  /** The provider's login for the item's author, such as a GitHub login. */
  author?: string | null;
  project?: string | null;
  criterion: string;
  mapping_key?: string | null;
  variables?: Record<string, string>;
  draft: { title: string; prompt: string };
  dismissed: boolean;
  /** How the item was hidden: `trigger` until its content changes, `item` for good. */
  dismissal?: "item" | "trigger";
  /** Identifies the published occurrence, echoed on a trigger dismissal. */
  trigger?: string;
  started_session?: StartedSession;
  /** What Start would run for this item, resolved for its Project. */
  start?: {
    agent: string;
    view: "structured" | "terminal";
    worktree: boolean;
    sandbox: boolean;
    project?: { name: string; path: string };
  };
  /** The source closed or changed; the row is dimmed and cannot start. */
  stale?: boolean;
  /** The registered Project the item resolves to; the provider's `project` is only a hint. */
  resolved_project?: { name: string; path: string } | null;
  /** Why auto start left this item alone, or that its start failed. */
  auto_note?: string;
}

export interface SuggestionsSnapshot {
  providers: SuggestionProvider[];
  items: SuggestionItem[];
  prefs: SuggestionPrefs;
}

export interface SuggestionPrepared {
  title: string;
  initial_prompt: string;
  source_ref: string;
  project: { name: string; path: string } | null;
  tool: string;
  /** True when a saved preset supplied these values; otherwise `tool` is only the fallback. */
  customized: boolean;
  /** The view a new session opens in, resolved like the wizard's default. */
  view: "structured" | "terminal";
  yolo: boolean;
  sandbox: boolean;
  worktree: boolean;
}
