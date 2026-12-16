import type { McpAccessChoice } from "./types";

export const MCP_ACCESS_OPTIONS: { value: McpAccessChoice; label: string }[] = [
  { value: "inherit", label: "Use the project, profile or global setting" },
  { value: "tree", label: "Own tree" },
  { value: "profile", label: "Whole profile" },
  { value: "full", label: "Everything" },
];

export const MCP_ACCESS_SUMMARY: Record<McpAccessChoice, string> = {
  inherit: "project, profile or global setting",
  tree: "itself, its sessions and its siblings",
  profile: "every live session in its profile",
  full: "no limit",
};

export const MCP_ACCESS_HINT =
  "Own tree is the Session, the Sessions it started and its siblings. Whole profile reaches every live Session in its profile. Everything has no limit. A sandboxed Session is held to its own tree, without siblings, at any setting. On a server with a login, saving a change needs a recent passphrase.";
