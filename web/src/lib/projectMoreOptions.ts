import type { McpAccessChoice } from "./types";

/** A project override: the global default, or set on or off for this project. */
export type OverrideChoice = "inherit" | "on" | "off";

export interface MoreOptionsValues {
  baseBranch: string;
  worktree: OverrideChoice;
  container: OverrideChoice;
  rename: OverrideChoice;
  /** The default agent's name, "" for the profile's. */
  agent: string;
  mcpAccess: McpAccessChoice;
}

const MCP_ACCESS_WORDS = { tree: "tools own tree", profile: "tools whole profile", full: "tools everything" } as const;

function listed(names: string[]): string {
  return names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
}

/**
 * The folded More options line, in the words the TUI's add-project form uses too (#6736): set values in order, then the
 * toggles left to the global default as one "<list>: global" part. MCP access inherits from the profile or global
 * setting, so only a set one is named.
 */
export function moreOptionsSummary(v: MoreOptionsValues): string {
  const parts: string[] = [];
  const base = v.baseBranch.trim();
  if (base) parts.push(`base ${base}`);
  const inherited: string[] = [];
  for (const [name, choice] of [
    ["worktree", v.worktree],
    ["container", v.container],
    ["rename", v.rename],
  ] as const) {
    if (choice === "inherit") inherited.push(name);
    else parts.push(`${name} ${choice}`);
  }
  if (v.agent) parts.push(`agent ${v.agent}`);
  if (v.mcpAccess !== "inherit") parts.push(MCP_ACCESS_WORDS[v.mcpAccess]);
  if (inherited.length) parts.push(`${listed(inherited)}: global`);
  return parts.join(" · ");
}

/** "Global default (on)" when the inherited value is known, else "Global default". */
export function globalDefaultLabel(value: boolean | undefined): string {
  return value === undefined ? "Global default" : `Global default (${value ? "on" : "off"})`;
}
