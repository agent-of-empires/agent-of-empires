export interface NavItem {
  title: string;
  href: string;
  /** Short blurb shown on the guides landing page. Unused by the sidebar. */
  description?: string;
}

export interface NavSection {
  title: string;
  items: NavItem[];
}

export const docsNav: NavSection[] = [
  {
    title: "Getting Started",
    items: [
      { title: "Introduction", href: "/docs/" },
      { title: "Installation", href: "/docs/installation/" },
      { title: "Quick Start", href: "/docs/quick-start/" },
    ],
  },
  {
    title: "Guides",
    items: [
      { title: "Container Sandbox", href: "/guides/sandbox/", description: "Run AI coding agents in isolated Docker, Podman, or Apple containers." },
      { title: "Claude Code Telemetry to Otari", href: "/guides/otari-telemetry/", description: "Export Claude Code usage from host and sandbox sessions to Otari." },
      { title: "Live Mode", href: "/guides/live-mode/", description: "Watch a session stream live and type into it from the TUI." },
      { title: "Repo Config & Hooks", href: "/guides/repo-config/", description: "Per-repo configuration and lifecycle hooks for sessions." },
      { title: "Git Worktrees", href: "/guides/worktrees/", description: "How AoE creates and cleans up a git worktree per session." },
      { title: "Multi-Repo Workspaces", href: "/guides/multi-repo-workspaces/", description: "Drive one session across several git repositories at once." },
      { title: "Scratch Sessions", href: "/guides/scratch-sessions/", description: "Throwaway sessions for quick experiments without a worktree." },
      { title: "Suggested Sessions", href: "/guides/suggested-sessions/", description: "Start sessions from suggestions that plugins publish, from the web dashboard or the TUI." },
      { title: "Diff View", href: "/guides/diff-view/", description: "Review a session's changes from the TUI or the web dashboard." },
      { title: "tmux Status Bar", href: "/guides/tmux-status-bar/", description: "Show live session status in your tmux status bar." },
      { title: "Tool Sessions", href: "/guides/tool-sessions/", description: "Run plain shell or tool sessions alongside your agents." },
      { title: "MCP Servers", href: "/guides/mcp-servers/", description: "Forward configured MCP servers to structured-view agents." },
      { title: "Controlling AoE over MCP", href: "/guides/mcp-control/", description: "Connect an agent to sessions through the daemon's MCP server." },
      { title: "Session Resume & Forking", href: "/guides/session-resume/", description: "Resume, fork, or import an agent conversation in a session." },
      { title: "Shell Completions", href: "/guides/shell-completions/", description: "Install and refresh tab-completion for the aoe CLI." },
      { title: "Sound Effects", href: "/docs/sounds/", description: "Play sounds when agents need input or finish work." },
      { title: "Push Notifications", href: "/docs/push-notifications/", description: "Get notified when a session needs your attention." },
    ],
  },
  {
    title: "Web Dashboard",
    items: [
      { title: "Overview", href: "/guides/web-dashboard/", description: "Remote access to your sessions from any browser." },
      { title: "Dashboard & Workspaces", href: "/guides/web/dashboard/", description: "The dashboard layout, session wizard, triage, settings, and profiles." },
      { title: "Terminal View", href: "/guides/web/terminal/", description: "A real terminal in the browser, backed by your tmux session." },
    ],
  },
  {
    title: "Structured View",
    items: [
      { title: "Overview", href: "/docs/structured-view/" },
      { title: "Quickstart", href: "/docs/structured-view/quickstart/" },
      { title: "Interface", href: "/docs/structured-view/interface/" },
      { title: "Modes, Approvals & Models", href: "/docs/structured-view/controls/" },
      { title: "Troubleshooting", href: "/docs/structured-view/troubleshooting/" },
    ],
  },
  {
    title: "Reference",
    items: [
      { title: "CLI Reference", href: "/docs/cli/reference/" },
      { title: "HTTP API Reference", href: "/docs/api/" },
      { title: "Telemetry", href: "/docs/telemetry/" },
      { title: "Configuration", href: "/docs/guides/configuration/" },
      { title: "Upgrades and Recovery", href: "/docs/upgrading/" },
      { title: "Plugins", href: "/docs/plugins/" },
      { title: "Plugin API Reference", href: "/docs/plugin-api/" },
    ],
  },
  {
    title: "Contributing",
    items: [
      { title: "Development", href: "/docs/development/" },
      { title: "Adding a New Agent", href: "/docs/development/adding-agents/" },
      { title: "Adding a Setting", href: "/docs/development/adding-settings/" },
      { title: "Releases", href: "/docs/development/releases/" },
      { title: "Writing Plugins", href: "/docs/development/writing-plugins/" },
    ],
  },
  {
    title: "Internals (Contributor)",
    items: [
      { title: "Structured View Internals", href: "/docs/development/internals/structured-view/" },
      { title: "Plugin System Internals", href: "/docs/development/internals/plugin-system/" },
    ],
  },
];

export function getFlatNavItems(): NavItem[] {
  return docsNav.flatMap((section) => section.items);
}

/** Section titles featured on the /guides/ landing page, in display order. */
const GUIDE_SECTION_TITLES = ["Guides", "Web Dashboard"];

/**
 * Sections to feature on the guides landing page. Derived from `docsNav` so the
 * landing page and the docs sidebar can never drift apart: add a guide once,
 * here, and it shows up in both places.
 */
export function getGuideSections(): NavSection[] {
  return GUIDE_SECTION_TITLES.map((title) => {
    const section = docsNav.find((s) => s.title === title);
    if (!section) {
      throw new Error(`getGuideSections: no docsNav section titled "${title}"`);
    }
    return section;
  });
}
