import type {
  AgentInfo,
  CreateFailure,
  GroupInfo,
  McpAccessChoice,
  ProfileInfo,
  ProjectOverrides,
} from "../../lib/types";
import { normalizeProjectPathKey } from "../../lib/registeredProjects";
import { failureFields } from "./createFailureView";
import { slugifyBranch } from "./sessionNames";

export interface WizardData {
  path: string;
  title: string;
  worktreeBranch: string;
  worktreeBranchDirty: boolean;
  useWorktree: boolean;
  /** Profile-resolved worktree default, independent of any project override. */
  profileWorktreeDefault: boolean;
  /** The selected saved project's worktree override; outranks `profileWorktreeDefault`. */
  projectWorktreeOverride: boolean | undefined;
  /** Profile-resolved sandbox default, independent of any project override. */
  profileSandboxDefault: boolean;
  /** The selected saved project's sandbox override; outranks `profileSandboxDefault`. */
  projectSandboxOverride: boolean | undefined;
  /** Profile-resolved tool default, independent of any project override. */
  profileToolDefault: string;
  /** The selected saved project's agent; outranks `profileToolDefault`. */
  projectToolOverride: string | undefined;
  /** The agent this session would run without a project: the manual pick, else the profile
   *  default, else the remembered one. A departed project's agent must not outlive it. */
  baseTool: string;
  /** Set only by a direct tool choice, so a project seed does not clobber it. */
  toolDirty: boolean;
  /** Set only by a direct `sandboxEnabled` edit, so a project override seed does not clobber it. */
  sandboxDirty: boolean;
  /** Set only by a direct `useWorktree` edit, so an unrelated profile-field edit does not block
   *  a project override seed. */
  worktreeDirty: boolean;
  /** Start in a workspace directory even with one repo. Attaching to an existing branch overrides it. */
  useWorkspace: boolean;
  workspaceDirty: boolean;
  /** Attach to an existing branch's worktree (`create_new_branch: false`). */
  attachExisting: boolean;
  /** Empty means the project's default branch. */
  baseBranch: string;
  group: string;
  tool: string;
  profile: string;
  yoloMode: boolean;
  mcpAccess: McpAccessChoice;
  sandboxEnabled: boolean;
  sandboxImage: string;
  /** "Pull latest image first"; null until the user chooses, so the offer's default applies. */
  pullLatestImage: boolean | null;
  extraEnv: string[];
  hookEnv: string[];
  extraRepoPaths: string[];
  /** Per extra repo base branch, keyed by path; outranks `baseBranch`. */
  repoBases: Record<string, string>;
  customInstruction: string;
  initialPrompt: string;
  /** Send the suggestion's source text as `issue_text`; the text itself stays out of state. */
  includeIssueText: boolean;
  extraArgs: string;
  commandOverride: string;
  /** Set when the user edits an agent-step field after defaults were applied. */
  profileDirty: boolean;
  /** Mutually exclusive with `path`, `extraRepoPaths` and `useWorktree` (enforced in SET_FIELD). */
  scratch: boolean;
  /** Optimistically true until the wizard's probe says otherwise; false forces `useWorktree` off. */
  pathIsGitRepo: boolean;
  /** Per-session structured view choice, seeded from `acp.structured_view`; deliberately
   *  not persisted or tracked in `profileDirty`. */
  useStructuredView: boolean;
  /** False when the profile's `acp.structured_view` is `off`: the toggle is hidden and the view stays off. */
  structuredViewOffered: boolean;
  /** `acp.structured_view` picks Structured for every Agent; the Agent list below narrows it. */
  profileStructuredDefault: boolean;
  /** `acp.structured_view_agents`: Agents whose new Sessions open in Structured view. */
  structuredViewAgents: string[];
  /** Set by a direct `useStructuredView` edit so mount-time seeding keeps it. */
  structuredViewDirty: boolean;
  agentModel: string;
  agentEffort: string;
  /** Existing native ACP session id to import and resume. */
  importAcpSessionId: string;
  [key: string]: unknown;
}

export interface WizardState {
  data: WizardData;
  /** The profile the Daemon serves, used while `data.profile` is unset: the wizard resolves
   *  agents and defaults for it, so the reducer must name it too. */
  servedProfile: string;
  isSubmitting: boolean;
  error: string | null;
  /** A create the server refused, shown as the failure box instead of `error`. */
  failure: CreateFailure | null;
  agents: AgentInfo[];
  /** Until "ready", which agents always run in Yolo mode is unknown. "missing": the profile is gone. */
  agentsStatus: "loading" | "ready" | "failed" | "missing";
  /** Which profile `agents` and `agentsStatus` describe; any other profile is still loading. */
  agentsFor: string | null;
  /** The project `agents` was fetched for; its `acp_create_ready` holds only for that project. */
  agentsProject: string | null;
  groups: GroupInfo[];
  /** Which profile `groups` was fetched for; any other profile sees no Groups. */
  groupsFor: string | null;
  profiles: ProfileInfo[];
  dockerAvailable: boolean;
  /** The configured Container runtime's display name; null when the probe failed. */
  dockerRuntimeName: string | null;
  /** The Docker probe has answered, even if the answer was a failure. */
  dockerChecked: boolean;
}

export type Action =
  | { type: "SET_FIELD"; field: string; value: unknown }
  | { type: "SUBMIT_START" }
  | { type: "SUBMIT_ERROR"; error: string }
  | { type: "SUBMIT_FAILED"; failure: CreateFailure }
  | { type: "SUBMIT_SUCCESS" }
  | { type: "SUBMIT_CANCEL" }
  /** `resetTool` replaces a remembered tool the list no longer offers; it is not a user edit, so profileDirty stays. */
  | {
      type: "SET_AGENTS";
      agents: AgentInfo[];
      agentsFor: string;
      agentsProject: string;
      resetTool?: string;
    }
  | { type: "AGENTS_FAILED"; agentsFor: string; missing: boolean }
  | { type: "SET_GROUPS"; groups: GroupInfo[]; groupsFor: string }
  | { type: "SET_PROFILES"; profiles: ProfileInfo[] }
  | { type: "SET_DOCKER"; available: boolean; runtimeName: string | null }
  | {
      type: "APPLY_PROFILE_DEFAULTS";
      yoloMode: boolean;
      sandboxEnabled: boolean;
      worktreeEnabled: boolean;
      workspaceByDefault: boolean;
      tool: string;
      extraEnv: string[];
      agentModel?: string;
      agentEffort?: string;
      useStructuredView?: boolean;
      structuredViewOffered?: boolean;
      profileStructuredDefault?: boolean;
      structuredViewAgents?: string[];
      /** Mount-time seeding sets this so a late settings response cannot clobber user edits. */
      skipIfDirty?: boolean;
      /** With `skipIfDirty`, the fields set by hand or by a restored draft. Only those are
       *  kept; without it one early edit keeps every profile field. */
      edited?: readonly string[];
    }
  /** `path`, when set, drops the seed if the selected path has since changed. */
  /** A confirmed profile pick drops the hand-set view; edits made afterward still win over its response. */
  | { type: "RESET_STRUCTURED_VIEW_DIRTY" }
  | { type: "SEED_PROJECT_OVERRIDES"; overrides: ProjectOverrides | undefined; path?: string }
  | { type: "SET_SERVED_PROFILE"; profile: string };

export const initialData: WizardData = {
  path: "",
  title: "",
  worktreeBranch: "",
  worktreeBranchDirty: false,
  // Matches the backend `worktree.enabled` default; seeded from settings on mount.
  useWorktree: false,
  profileWorktreeDefault: false,
  projectWorktreeOverride: undefined,
  profileSandboxDefault: false,
  projectSandboxOverride: undefined,
  profileToolDefault: "",
  projectToolOverride: undefined,
  baseTool: "",
  toolDirty: false,
  sandboxDirty: false,
  worktreeDirty: false,
  useWorkspace: false,
  workspaceDirty: false,
  attachExisting: false,
  baseBranch: "",
  group: "",
  tool: "claude",
  profile: "",
  yoloMode: false,
  mcpAccess: "inherit",
  sandboxEnabled: false,
  sandboxImage: "",
  pullLatestImage: null,
  extraEnv: [],
  hookEnv: [],
  extraRepoPaths: [],
  repoBases: {},
  profileDirty: false,
  customInstruction: "",
  initialPrompt: "",
  includeIssueText: false,
  extraArgs: "",
  commandOverride: "",
  scratch: false,
  pathIsGitRepo: true,
  useStructuredView: true,
  structuredViewOffered: true,
  profileStructuredDefault: true,
  structuredViewAgents: [],
  structuredViewDirty: false,
  agentModel: "",
  agentEffort: "",
  importAcpSessionId: "",
};

// Tracked even without a profile so mount-time seeding does not stomp early edits.
export const PROFILE_FIELDS = [
  "yoloMode",
  "sandboxEnabled",
  "useWorktree",
  "useWorkspace",
  "tool",
  "extraEnv",
  "agentModel",
  "agentEffort",
];

function setField(data: WizardData, field: string, value: unknown): WizardData {
  const next = { ...data, [field]: value };
  if (field === "title" && !data.worktreeBranchDirty && !data.importAcpSessionId) {
    next.worktreeBranch = slugifyBranch(String(value));
  }
  // Any branch edit, even clearing it, stops the title mirror.
  if (field === "worktreeBranch") next.worktreeBranchDirty = true;
  // The seeded model and effort belong to the previous agent; unset, the server uses the new agent's defaults.
  if (field === "tool" && value !== data.tool) Object.assign(next, { agentModel: "", agentEffort: "" });
  // A direct choice is what the session falls back to once no project applies.
  if (field === "tool") next.baseTool = String(value);
  if (field === "scratch" && value === true) {
    Object.assign(next, {
      path: "",
      extraRepoPaths: [],
      repoBases: {},
      useWorktree: false,
      pathIsGitRepo: true,
      importAcpSessionId: "",
      // The project's overrides leave with it; only a manual sandbox choice outlives it.
      projectWorktreeOverride: undefined,
      projectSandboxOverride: undefined,
      projectToolOverride: undefined,
    });
    if (!data.sandboxDirty) next.sandboxEnabled = data.profileSandboxDefault;
    // The project's agent leaves with it; a hand-picked one stays.
    const scratchTool = data.baseTool || data.tool;
    if (!data.toolDirty && scratchTool !== data.tool) {
      Object.assign(next, { tool: scratchTool, agentModel: "", agentEffort: "" });
      if (!next.structuredViewDirty) next.useStructuredView = defaultStructuredView(next, scratchTool);
    }
  }
  if (
    (field === "path" && typeof value === "string" && value.length > 0) ||
    (field === "extraRepoPaths" && Array.isArray(value) && value.length > 0)
  ) {
    next.scratch = false;
    // Extra repos each get a new worktree, so they cannot share an attached primary one.
    if (field === "extraRepoPaths") {
      next.attachExisting = false;
      // The attached branch already exists, so it cannot seed a new branch in every repo.
      if (data.attachExisting) Object.assign(next, { worktreeBranch: "", worktreeBranchDirty: false });
    }
    // The import picker dispatches `importAcpSessionId` after `path`, so its own pick survives.
    next.importAcpSessionId = "";
  }
  if (field === "importAcpSessionId" && value) {
    Object.assign(next, {
      scratch: false,
      useWorktree: false,
      sandboxEnabled: false,
      attachExisting: false,
      extraRepoPaths: [],
      repoBases: {},
      worktreeBranch: "",
      baseBranch: "",
      projectWorktreeOverride: undefined,
      projectSandboxOverride: undefined,
      projectToolOverride: undefined,
      worktreeDirty: false,
      sandboxDirty: false,
    });
  }
  if (field === "path") next.pathIsGitRepo = true;
  if (field === "pathIsGitRepo" && value === false) next.useWorktree = false;
  if (PROFILE_FIELDS.includes(field)) next.profileDirty = true;
  if (field === "tool") {
    next.toolDirty = true;
    // Each Agent can carry its own default view, so another Agent's view is not its own.
    if (!next.structuredViewDirty && !next.importAcpSessionId)
      next.useStructuredView = defaultStructuredView(next, String(value));
  }
  if (field === "useWorktree") next.worktreeDirty = true;
  if (field === "useWorkspace") next.workspaceDirty = true;
  if (field === "sandboxEnabled") next.sandboxDirty = true;
  if (field === "useStructuredView") next.structuredViewDirty = true;
  // An import is the one thing that outranks `off`, so the choice it forced ends with it.
  if (data.importAcpSessionId && !next.importAcpSessionId && !next.structuredViewOffered) {
    next.useStructuredView = false;
  }
  return next;
}

/** The view `tool` opens in when the user has not chosen one: its own opt-in outranks the
 *  profile default, and `off` offers no Structured view at all. Agent names are trimmed as
 *  the Daemon trims them, so a padded entry still names its Agent. */
function defaultStructuredView(
  data: Pick<WizardData, "structuredViewOffered" | "profileStructuredDefault" | "structuredViewAgents">,
  tool: string,
): boolean {
  return (
    data.structuredViewOffered &&
    (data.structuredViewAgents.some((agent) => agent.trim() === tool) || data.profileStructuredDefault)
  );
}

/** The profile's agent, model, effort, environment and Yolo for the fields not in `edited`,
 *  so a draft that changed one of them still opens on the profile's values for the rest. */
function untouchedProfileDefaults(
  data: WizardData,
  edited: readonly string[],
  defaults: { yoloMode: boolean; extraEnv: string[]; tool: string; agentModel?: string; agentEffort?: string },
  tool: string,
): Partial<WizardData> {
  const kept = (field: string) => edited.includes(field);
  // The seeded model and effort describe `defaults.tool`, and a kept one describes the kept agent.
  const seeded = tool === (defaults.tool || data.tool);
  const scoped = (field: "agentModel" | "agentEffort") =>
    kept(field) && tool === data.tool ? data[field] : seeded ? (defaults[field] ?? "") : "";
  return {
    tool,
    yoloMode: kept("yoloMode") ? data.yoloMode : defaults.yoloMode,
    extraEnv: kept("extraEnv") ? data.extraEnv : defaults.extraEnv,
    agentModel: scoped("agentModel"),
    agentEffort: scoped("agentEffort"),
  };
}

/** Replays field edits as direct ones, dirty flags included. */
export function applyEdits(data: WizardData, edits: Array<[string, unknown]>): WizardData {
  return edits.reduce((d, [field, value]) => setField(d, field, value), data);
}

/** An import (structured on disk) outranks everything; `off` outranks a hand-set view. */
function seededStructuredView(data: WizardData, action: { useStructuredView?: boolean }, offered: boolean): boolean {
  if (data.importAcpSessionId) return data.useStructuredView;
  if (!offered) return false;
  if (data.structuredViewDirty) return data.useStructuredView;
  return action.useStructuredView ?? data.useStructuredView;
}

const NO_AGENTS: AgentInfo[] = [];

/** The profile this wizard resolves to: an explicit pick, else the one the Daemon serves. */
function profileKey(state: WizardState): string {
  return state.data.profile || state.servedProfile;
}

/** The loaded agent list, when it answers for `profile`; a list for another profile is still loading. */
function listFor(state: WizardState, profile: string): AgentInfo[] | null {
  return state.agentsStatus === "ready" && state.agentsFor === profile ? state.agents : null;
}

/** `tool` when the list offers it. An unloaded list offers nothing yet, so it keeps the name. */
function offeredTool(listed: AgentInfo[] | null, tool: string | undefined): string | undefined {
  return tool && (!listed || listed.some((a) => a.name === tool)) ? tool : undefined;
}

/** The agent list for `profile`: one loaded for another profile reads as still loading. One loaded
 *  for another `project` keeps its agents but not their `acp_create_ready`, which may differ there. */
export function agentsView(
  state: Pick<WizardState, "agents" | "agentsStatus" | "agentsFor" | "agentsProject">,
  profile: string,
  project: string,
): { agents: AgentInfo[]; agentsStatus: WizardState["agentsStatus"] } {
  if (state.agentsFor !== profile) return { agents: NO_AGENTS, agentsStatus: "loading" };
  const agents =
    state.agentsProject === project ? state.agents : state.agents.map(({ acp_create_ready: _, ...a }) => a);
  return { agents, agentsStatus: state.agentsStatus };
}

export function reducer(state: WizardState, action: Action): WizardState {
  const next = reduce(state, action);
  const { failure } = next;
  if (failure && failure === state.failure && failureFields(failure).some((f) => next.data[f] !== state.data[f]))
    return { ...next, failure: null };
  return next;
}

function reduce(state: WizardState, action: Action): WizardState {
  switch (action.type) {
    case "SET_FIELD":
      return { ...state, data: setField(state.data, action.field, action.value), error: null };
    case "RESET_STRUCTURED_VIEW_DIRTY":
      return { ...state, data: { ...state.data, structuredViewDirty: false } };
    case "SET_SERVED_PROFILE":
      return action.profile === state.servedProfile ? state : { ...state, servedProfile: action.profile };
    case "SEED_PROJECT_OVERRIDES": {
      if (state.data.importAcpSessionId || state.data.scratch) return state;
      // A manual toggle wins; still record the override for a later profile reset.
      // Same path identity as the registry lookup: `/repo/` and `/repo` are one project.
      if (
        action.path !== undefined &&
        normalizeProjectPathKey(action.path) !== normalizeProjectPathKey(state.data.path)
      )
        return state;
      const projectWorktreeOverride = action.overrides?.worktree_enabled;
      const projectSandboxOverride = action.overrides?.sandbox_enabled;
      const { data } = state;
      // An agent this profile does not offer cannot run here, so the project reads as having none.
      const projectToolOverride = offeredTool(listFor(state, profileKey(state)), action.overrides?.default_tool);
      // A project with no agent inherits the profile's, which may still be loading. With neither,
      // fall back to what the session would run outside a project, not to the one being left.
      const fallback = data.profileToolDefault || data.baseTool || data.tool;
      const baseTool = data.toolDirty ? data.tool : fallback;
      const tool = data.toolDirty ? data.tool : (projectToolOverride ?? fallback);
      const useWorktree = data.worktreeDirty
        ? data.useWorktree
        : data.scratch || data.pathIsGitRepo === false
          ? false
          : (projectWorktreeOverride ?? data.profileWorktreeDefault);
      const sandboxEnabled = data.sandboxDirty
        ? data.sandboxEnabled
        : (projectSandboxOverride ?? data.profileSandboxDefault);
      return {
        ...state,
        data: {
          ...data,
          projectWorktreeOverride,
          projectSandboxOverride,
          projectToolOverride,
          useWorktree,
          sandboxEnabled,
          tool,
          baseTool,
          // Whoever the new agent is, another agent's model and effort are not its defaults,
          // and its own default view is not the departing one's.
          ...(tool !== data.tool && { agentModel: "", agentEffort: "" }),
          ...(tool !== data.tool &&
            !data.structuredViewDirty && { useStructuredView: defaultStructuredView(data, tool) }),
        },
      };
    }
    case "SUBMIT_START":
      return { ...state, isSubmitting: true, error: null, failure: null };
    case "SUBMIT_ERROR":
      return { ...state, isSubmitting: false, error: action.error, failure: null };
    case "SUBMIT_FAILED":
      return { ...state, isSubmitting: false, error: null, failure: action.failure };
    case "SUBMIT_SUCCESS":
      return { ...state, isSubmitting: false };
    case "SUBMIT_CANCEL":
      return { ...state, isSubmitting: false, error: null, failure: null };
    case "SET_AGENTS": {
      // A remembered agent the list drops must not survive as the fallback a departed project
      // restores, whether or not a project's agent is the one showing.
      const offered = (tool: string | undefined) => !tool || action.agents.some((a) => a.name === tool);
      const baseTool = offered(state.data.baseTool)
        ? state.data.baseTool
        : (action.resetTool ?? action.agents[0]?.name ?? "claude");
      // Same for a profile default already applied by a settings response that beat the list: a
      // project seed or Scratch would otherwise restore an agent this profile cannot run.
      const profileToolDefault =
        action.agentsFor === profileKey(state) && !offered(state.data.profileToolDefault)
          ? ""
          : state.data.profileToolDefault;
      // A project's agent this list drops is not one the session can run: drop the override with it
      // and show what the session would run instead, as a project seed would.
      const projectToolOverride =
        action.agentsFor === profileKey(state) && !offered(state.data.projectToolOverride)
          ? undefined
          : state.data.projectToolOverride;
      // The agent showing is one this list drops: the project's, or the profile default it inherited.
      const lostTool =
        (projectToolOverride !== state.data.projectToolOverride &&
          state.data.tool === state.data.projectToolOverride) ||
        (profileToolDefault !== state.data.profileToolDefault && state.data.tool === state.data.profileToolDefault);
      const reconciled =
        baseTool !== state.data.baseTool ||
        profileToolDefault !== state.data.profileToolDefault ||
        projectToolOverride !== state.data.projectToolOverride;
      const viewed = (data: typeof state.data, tool: string) =>
        data.structuredViewDirty || data.importAcpSessionId
          ? {}
          : { useStructuredView: defaultStructuredView(data, tool) };
      const data = action.resetTool
        ? {
            ...state.data,
            tool: action.resetTool,
            baseTool,
            profileToolDefault,
            projectToolOverride,
            agentModel: "",
            agentEffort: "",
            ...viewed(state.data, action.resetTool),
          }
        : reconciled
          ? {
              ...state.data,
              baseTool,
              profileToolDefault,
              projectToolOverride,
              ...(lostTool && { tool: profileToolDefault || baseTool, agentModel: "", agentEffort: "" }),
              ...(lostTool && viewed(state.data, profileToolDefault || baseTool)),
            }
          : state.data;
      return {
        ...state,
        data,
        agents: action.agents,
        agentsStatus: "ready",
        agentsFor: action.agentsFor,
        agentsProject: action.agentsProject,
      };
    }
    case "AGENTS_FAILED":
      // Another project's list for this Profile stays usable; only its readiness is dropped.
      if (action.agentsFor === state.agentsFor && state.agentsStatus === "ready" && !action.missing) return state;
      return {
        ...state,
        // A retry for the same Profile keeps its list; another Profile's list must not be read for it.
        agents: action.agentsFor === state.agentsFor ? state.agents : [],
        agentsStatus: action.missing ? "missing" : "failed",
        agentsFor: action.agentsFor,
      };
    case "SET_GROUPS":
      return { ...state, groups: action.groups, groupsFor: action.groupsFor };
    case "SET_PROFILES":
      return { ...state, profiles: action.profiles };
    case "SET_DOCKER":
      return {
        ...state,
        dockerAvailable: action.available,
        dockerRuntimeName: action.runtimeName,
        dockerChecked: true,
      };
    case "APPLY_PROFILE_DEFAULTS": {
      // A remembered or prefilled path can resolve its repo probe before this arrives, so the
      // seeded default must not flip a worktree back on for a scratch session or a non-repo path.
      const resolvedUseWorktree = () =>
        state.data.importAcpSessionId || state.data.scratch || state.data.pathIsGitRepo === false
          ? false
          : (state.data.projectWorktreeOverride ?? action.worktreeEnabled);
      const keepWorktree = !!action.skipIfDirty && state.data.worktreeDirty;
      const keepSandbox = !!action.skipIfDirty && state.data.sandboxDirty;
      const structuredViewOffered = action.structuredViewOffered ?? state.data.structuredViewOffered;
      const profileStructuredDefault = action.profileStructuredDefault ?? state.data.profileStructuredDefault;
      const structuredViewAgents = action.structuredViewAgents ?? state.data.structuredViewAgents;
      const resolvedSandbox = state.data.importAcpSessionId
        ? false
        : (state.data.projectSandboxOverride ?? action.sandboxEnabled);
      // A prefilled or typed agent survives the initial load; a confirmed profile reset discards
      // it, so its ownership flag goes with the choice it described.
      const keepTool = !!action.skipIfDirty && state.data.toolDirty;
      // The list can already be loaded for this profile when the settings response arrives, so a
      // default it does not offer is not a tool this session can run: keep the fallback instead.
      const known = !!listFor(state, profileKey(state));
      const seededTool =
        known && action.tool && !state.agents.some((a) => a.name === action.tool)
          ? state.data.baseTool || state.data.tool
          : action.tool;
      const baseTool = keepTool ? state.data.tool : seededTool || state.data.baseTool || state.data.tool;
      const resolvedTool = keepTool ? state.data.tool : (state.data.projectToolOverride ?? baseTool);
      // The view follows the Agent the branch keeps, not whichever one the settings seeded.
      const defaultViewFor = (tool: string) =>
        defaultStructuredView({ structuredViewOffered, profileStructuredDefault, structuredViewAgents }, tool);
      const useStructuredView = seededStructuredView(
        state.data,
        { useStructuredView: defaultViewFor(resolvedTool) },
        structuredViewOffered,
      );
      // The seeded model and effort describe `action.tool`; another agent's are not its defaults.
      // Without a `default_tool` the settings still carry the current agent's model and effort.
      const agentDefaults =
        resolvedTool === (action.tool || state.data.tool)
          ? { agentModel: action.agentModel ?? "", agentEffort: action.agentEffort ?? "" }
          : { agentModel: "", agentEffort: "" };
      if (action.skipIfDirty && state.data.profileDirty) {
        // Still record the real default, or a later project with no override falls back to `false`.
        // The view is not a profile-tracked field, so it seeds past other edits, for the tool
        // this branch keeps rather than the one the settings seeded.
        return {
          ...state,
          data: {
            ...state.data,
            useStructuredView: seededStructuredView(
              state.data,
              { useStructuredView: defaultViewFor(action.edited ? resolvedTool : state.data.tool) },
              structuredViewOffered,
            ),
            structuredViewOffered,
            profileStructuredDefault,
            structuredViewAgents,
            profileWorktreeDefault: action.worktreeEnabled,
            profileSandboxDefault: action.sandboxEnabled,
            profileToolDefault: seededTool,
            // The fallback scratch restores follows the new default unless the user chose.
            baseTool: state.data.toolDirty ? state.data.tool : seededTool || state.data.baseTool,
            useWorktree: state.data.worktreeDirty ? state.data.useWorktree : resolvedUseWorktree(),
            useWorkspace: state.data.workspaceDirty ? state.data.useWorkspace : action.workspaceByDefault,
            sandboxEnabled: state.data.sandboxDirty ? state.data.sandboxEnabled : resolvedSandbox,
            ...(action.edited && untouchedProfileDefaults(state.data, action.edited, action, resolvedTool)),
          },
        };
      }
      return {
        ...state,
        data: {
          ...state.data,
          yoloMode: action.yoloMode,
          sandboxEnabled: keepSandbox ? state.data.sandboxEnabled : resolvedSandbox,
          profileSandboxDefault: action.sandboxEnabled,
          // A prefilled or typed choice survives the first load; a profile reset drops it.
          useWorktree: keepWorktree ? state.data.useWorktree : resolvedUseWorktree(),
          profileWorktreeDefault: action.worktreeEnabled,
          profileToolDefault: seededTool,
          useWorkspace: action.workspaceByDefault,
          workspaceDirty: false,
          // The project's agent outranks the profile's, whichever resolved first.
          tool: resolvedTool,
          baseTool,
          toolDirty: keepTool,
          extraEnv: action.extraEnv,
          ...agentDefaults,
          useStructuredView,
          structuredViewOffered,
          profileStructuredDefault,
          structuredViewAgents,
          profileDirty: false,
          worktreeDirty: keepWorktree,
          sandboxDirty: keepSandbox,
        },
      };
    }
    default:
      return state;
  }
}
