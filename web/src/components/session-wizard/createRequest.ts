import type { CreateSessionRequest } from "../../lib/types";
import type { WizardData } from "./wizardReducer";

/** The create payload for the wizard state. Scratch omits every worktree field
 *  (the server rejects scratch plus a worktree branch); the server re-validates
 *  structured view capability. A plain create leaves `view` unset so the Daemon resolves the
 *  runtime from the Agent and its config; a prefill or fork that names a runtime sends one, an
 *  active import always sends `structured`, and Create without setup names the displayed
 *  `structured` view so skipping its adapter hook cannot fall back to Terminal. `pullLatest`: the
 *  "Pull latest image first" box is offered and checked. */
export function buildCreateRequest(
  d: WizardData,
  acpCapable: boolean,
  {
    skipOnCreate = false,
    pullLatest = false,
    issueText,
  }: { skipOnCreate?: boolean; pullLatest?: boolean; issueText?: string } = {},
): CreateSessionRequest {
  const worktree = !d.scratch && d.useWorktree;
  const newBranch = worktree && !d.attachExisting;
  const structured = acpCapable && d.useStructuredView;
  return {
    path: d.scratch ? "" : d.path,
    tool: d.tool,
    title: d.title || undefined,
    group: d.group || undefined,
    yolo_mode: d.yoloMode,
    mcp_access: d.mcpAccess === "inherit" ? undefined : d.mcpAccess,
    worktree_enabled: worktree,
    worktree_branch: worktree && d.worktreeBranchDirty && d.worktreeBranch.trim() ? d.worktreeBranch.trim() : undefined,
    create_new_branch: newBranch,
    workspace: (newBranch && d.useWorkspace) || undefined,
    base_branch: newBranch && d.baseBranch.trim() ? d.baseBranch.trim() : undefined,
    sandbox: d.sandboxEnabled,
    sandbox_image: d.sandboxEnabled ? d.sandboxImage : undefined,
    pull_latest_image: (d.sandboxEnabled && structured && pullLatest) || undefined,
    extra_env: d.sandboxEnabled && d.extraEnv.length > 0 ? d.extraEnv.filter(Boolean) : undefined,
    hook_env: d.sandboxEnabled && d.hookEnv.some(Boolean) ? d.hookEnv.filter(Boolean) : undefined,
    extra_repo_paths: !d.scratch && d.extraRepoPaths.length > 0 ? d.extraRepoPaths : undefined,
    // A base is meaningless when attaching to an existing branch.
    repo_bases: newBranch
      ? d.extraRepoPaths
          .map((p) => ({ repo: p, base_branch: (d.repoBases[p] ?? "").trim() }))
          .filter((r) => r.base_branch)
      : undefined,
    extra_args: d.extraArgs || undefined,
    command_override: d.commandOverride || undefined,
    custom_instruction: d.customInstruction || undefined,
    initial_prompt: d.initialPrompt.trim() ? d.initialPrompt : undefined,
    issue_text: d.includeIssueText && issueText ? issueText : undefined,
    profile: d.profile || undefined,
    view: d.importAcpSessionId
      ? "structured"
      : d.structuredViewDirty
        ? structured
          ? "structured"
          : "terminal"
        : skipOnCreate && structured
          ? "structured"
          : undefined,
    agent_model: structured && d.agentModel ? d.agentModel : undefined,
    agent_effort: structured && d.agentEffort ? d.agentEffort : undefined,
    scratch: d.scratch || undefined,
    skip_on_create: skipOnCreate || undefined,
    import_acp_session_id: d.importAcpSessionId || undefined,
  };
}

/** Whether the form can be sent at all; Launch and the failure box's resends share it.
 *  Scratch and name-only sessions get their directory from the server. */
export function launchEligible(
  data: Pick<WizardData, "path" | "tool" | "scratch">,
  { ready, offline, nameOnly }: { ready: boolean; offline: boolean; nameOnly: boolean },
): boolean {
  return ready && !offline && (nameOnly || data.scratch || !!data.path) && !!data.tool;
}
