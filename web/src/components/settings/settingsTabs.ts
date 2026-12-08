const TAB_IDS = [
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
] as const;

export type TabId = (typeof TAB_IDS)[number];

const ALL_TAB_IDS: ReadonlySet<string> = new Set(TAB_IDS);

export function isTabId(value: unknown): value is TabId {
  return typeof value === "string" && ALL_TAB_IDS.has(value);
}
