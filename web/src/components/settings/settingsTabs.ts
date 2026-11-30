export type TabId =
  | "profiles"
  | "session"
  | "sandbox"
  | "worktree"
  | "theme"
  | "diff"
  | "sound"
  | "tmux"
  | "systemd"
  | "updates"
  | "telemetry"
  | "notifications"
  | "panels"
  | "terminal"
  | "security"
  | "devices"
  | "structured-view"
  | "mcp"
  | "skills"
  | "suggestions"
  | "logging"
  | "logs"
  | "plugins"
  | "cityhall";

const ALL_TAB_IDS = new Set<TabId>([
  "profiles",
  "session",
  "sandbox",
  "worktree",
  "theme",
  "diff",
  "sound",
  "tmux",
  "systemd",
  "updates",
  "telemetry",
  "notifications",
  "panels",
  "terminal",
  "security",
  "devices",
  "structured-view",
  "mcp",
  "skills",
  "suggestions",
  "logging",
  "logs",
  "plugins",
  "cityhall",
]);

export function isTabId(value: unknown): value is TabId {
  return typeof value === "string" && ALL_TAB_IDS.has(value as TabId);
}
