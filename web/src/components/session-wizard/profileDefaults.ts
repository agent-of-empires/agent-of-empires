import type { fetchSettings } from "../../lib/api";
import type { Action } from "./wizardReducer";

type Settings = NonNullable<Awaited<ReturnType<typeof fetchSettings>>>;
type Obj = Record<string, unknown> | undefined;

/** The launch knobs a profile seeds, without the dispatch bookkeeping. */
export type ProfileDefaults = Omit<Extract<Action, { type: "APPLY_PROFILE_DEFAULTS" }>, "type" | "skipIfDirty">;

/**
 * Reads a profile's settings payload into wizard defaults. `preferredTool` wins
 * over the profile's own default; `currentTool` only picks the ACP entry when
 * neither names a tool, and the reducer seeds it only if the form keeps that tool.
 */
export function profileDefaults(settings: Settings, preferredTool: string, currentTool: string): ProfileDefaults {
  const session = settings.session;
  const sandbox = settings.sandbox;
  const worktree = settings.worktree;
  const tool = preferredTool || (session?.default_tool as string) || "";
  const structuredView = settings.acp?.structured_view ?? "auto";
  // Agents that open in Structured view whatever the profile-wide setting says.
  const structuredViewAgents = Array.isArray(settings.acp?.structured_view_agents)
    ? (settings.acp?.structured_view_agents as unknown[]).filter((v): v is string => typeof v === "string")
    : [];
  // `acp_defaults` lives in the [acp] section, not [session] (moved by v019).
  const modelTool = tool || currentTool;
  const acp = (settings.acp?.acp_defaults as Obj)?.[modelTool] as Obj;
  return {
    yoloMode: (session?.yolo_mode_default as boolean) ?? false,
    sandboxEnabled: (sandbox?.enabled_by_default as boolean) ?? false,
    worktreeEnabled: (worktree?.enabled as boolean) ?? false,
    workspaceByDefault: (worktree?.workspace_by_default as boolean) ?? false,
    tool,
    // Without the profile env, an empty extra_env makes the backend use the wrong profile's env.
    extraEnv: Array.isArray(sandbox?.environment)
      ? (sandbox.environment as unknown[]).filter((v): v is string => typeof v === "string")
      : [],
    agentModel: typeof acp?.model === "string" ? acp.model : "",
    agentEffort: typeof acp?.effort === "string" ? acp.effort : "",
    modelTool,
    structuredViewOffered: structuredView !== "off",
    // A create that names no view resolves `auto` as terminal, so only an explicit
    // `structured` (or the Agent list, including a worker-only Agent) opens the worker runtime.
    profileStructuredDefault: structuredView === "structured",
    structuredViewAgents,
  };
}
