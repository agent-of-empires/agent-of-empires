#!/usr/bin/env node
// Syncs docs/ → website/src/pages/ (guides and docs pages).
//
// Single source of truth: docs/ contains the canonical markdown.
// This script strips the # Title line, rewrites relative links for the
// website URL scheme, and prepends Astro frontmatter.
// It also writes raw markdown copies, llms.txt and llms-full.txt to public/.
//
// Generated files are .gitignored; do NOT edit them by hand.

import { readFileSync, writeFileSync, mkdirSync } from "fs";
import { dirname, join } from "path";
import { fileURLToPath } from "url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, "..", "..");
const PAGES_DIR = join(__dirname, "..", "src", "pages");
const PUBLIC_DIR = join(__dirname, "..", "public");
const SITE = "https://www.agent-of-empires.com";

// All pages to sync. "source" is relative to repo root, "dest" is relative
// to website/src/pages/. Layout path is computed from dest depth.
const PAGES = [
  // --- Guides (docs/guides/ → pages/guides/) ---
  {
    source: "docs/guides/shell-completions.md",
    dest: "guides/shell-completions.md",
    title: "Shell Completions",
    description:
      "Install and refresh tab-completion for the aoe CLI in bash, zsh, fish, PowerShell, and elvish.",
  },
  {
    source: "docs/guides/diff-view.md",
    dest: "guides/diff-view.md",
    title: "Diff View",
    description:
      "Review a session's changes in the TUI and the web dashboard: split view, inline comments, and the per-repo base override.",
  },
  {
    source: "docs/guides/repo-config.md",
    dest: "guides/repo-config.md",
    title: "Repository Configuration & Hooks",
    description:
      "Per-repo configuration and hooks for Agent of Empires sessions.",
  },
  {
    source: "docs/guides/mcp-servers.md",
    dest: "guides/mcp-servers.md",
    title: "MCP Servers",
    description:
      "Forward configured MCP servers to structured-view agents via mcp.json.",
  },
  {
    source: "docs/guides/mcp-control.md",
    dest: "guides/mcp-control.md",
    title: "Controlling AoE over MCP",
    description:
      "Connect an agent to Agent of Empires sessions through the daemon's MCP server.",
  },
  {
    source: "docs/guides/sandbox.md",
    dest: "guides/sandbox.md",
    title: "Container Sandbox",
    description:
      "Run AI coding agents in isolated containers with Agent of Empires: Docker, Podman, or Apple Container.",
  },
  {
    source: "docs/guides/otari-telemetry.md",
    dest: "guides/otari-telemetry.md",
    title: "Claude Code Telemetry to Otari",
    description:
      "Export Claude Code usage from host and AoE sandbox sessions to a self-hosted Otari gateway.",
  },
  {
    source: "docs/guides/tmux-status-bar.md",
    dest: "guides/tmux-status-bar.md",
    title: "tmux Status Bar",
    description:
      "Configure the tmux status bar to display Agent of Empires session information.",
  },
  {
    source: "docs/guides/web-dashboard.md",
    dest: "guides/web-dashboard.md",
    title: "Web Dashboard",
    description:
      "Remote access to AI coding agent sessions from any browser with Agent of Empires.",
  },
  {
    source: "docs/guides/web/dashboard.md",
    dest: "guides/web/dashboard.md",
    title: "Dashboard & Workspaces",
    description:
      "The web dashboard layout: workspace sidebar, session wizard, command palette, sort and grouping, triage, settings, and profiles.",
  },
  {
    source: "docs/guides/web/terminal.md",
    dest: "guides/web/terminal.md",
    title: "Terminal View",
    description:
      "The browser agent and paired terminals: PTY relay, scrollback, reconnect behavior, WebSocket close codes, and read-only mode.",
  },
  {
    source: "docs/guides/worktrees.md",
    dest: "guides/worktrees.md",
    title: "Worktrees Reference",
    description:
      "Git worktree commands and configuration reference for Agent of Empires.",
  },
  {
    source: "docs/guides/session-resume.md",
    dest: "guides/session-resume.md",
    title: "Session Resume & Forking",
    description:
      "Persist, resume, fork, and import agent conversations across reboots, upgrades, and runtime rotations.",
  },
  {
    source: "docs/guides/multi-repo-workspaces.md",
    dest: "guides/multi-repo-workspaces.md",
    title: "Multi-Repo Workspaces",
    description:
      "Drive a single Agent of Empires session across several git repositories with the project registry and multi-select pickers.",
  },
  {
    source: "docs/guides/scratch-sessions.md",
    dest: "guides/scratch-sessions.md",
    title: "Scratch Sessions",
    description:
      "Launch a session in a fresh scratch directory under ~/.agent-of-empires/scratch/ with no project path. The directory is removed when the session is deleted.",
  },
  {
    source: "docs/guides/suggested-sessions.md",
    dest: "guides/suggested-sessions.md",
    title: "Suggested Sessions",
    description:
      "Start sessions from suggestions published by plugins, in the web dashboard or the TUI: set up, start, dismiss, templates and project mapping.",
  },
  {
    source: "docs/guides/live-mode.md",
    dest: "guides/live-mode.md",
    title: "Live Mode",
    description:
      "A feels-attached alternative to a full tmux attach: the dashboard stays visible while keystrokes relay to the agent. Covers the Ctrl+B leader menu, the collapsible sidebar, scrolling, and the exit chord.",
  },

  // --- Docs pages (docs/ → pages/docs/) ---
  {
    source: "docs/index.md",
    dest: "docs/index.md",
    title: "Agent of Empires",
    description:
      "An AI coding agent orchestrator with the building blocks for your own software factory: persistent sessions, worktrees and sandboxes, running locally on Linux and macOS.",
  },
  {
    source: "docs/plugins.md",
    dest: "docs/plugins.md",
    title: "Plugins",
    description:
      "Enable, disable, install, and update plugins from the CLI, TUI, or web dashboard; capability approvals, bundled plugins, and writing your own.",
  },
  {
    source: "docs/installation.md",
    dest: "docs/installation.md",
    title: "Installation",
    description:
      "Install Agent of Empires on Linux or macOS via the install script, Homebrew, or from source.",
  },
  {
    source: "docs/upgrading.md",
    dest: "docs/upgrading.md",
    title: "Upgrades and Recovery",
    description:
      "Schema upgrades and the Daemon, directory permissions, downgrade backups, and ownership recovery for Agent of Empires.",
  },
  {
    source: "docs/quick-start.md",
    dest: "docs/quick-start.md",
    title: "Quick Start",
    description:
      "Assemble Agent of Empires step by step: a first session, worktrees, sandboxes, suggested sessions and the web dashboard.",
  },
  {
    source: "docs/development.md",
    dest: "docs/development.md",
    title: "Development",
    description: "Build, run, and test Agent of Empires from source.",
  },
  {
    source: "docs/development/adding-agents.md",
    dest: "docs/development/adding-agents.md",
    title: "Adding a New Agent",
    description:
      "Step-by-step guide for adding support for a new AI coding agent to AoE.",
  },
  {
    source: "docs/development/adding-settings.md",
    dest: "docs/development/adding-settings.md",
    title: "Adding a Setting",
    description:
      "How to add a configuration setting with the single-source schema that drives the TUI, web dashboard, and server.",
  },
  {
    source: "docs/development/releases.md",
    dest: "docs/development/releases.md",
    title: "Releases",
    description:
      "Release-plz release PRs, the release pipeline, and the nightly channel for Agent of Empires maintainers.",
  },
  {
    source: "docs/development/internals/structured-view.md",
    dest: "docs/development/internals/structured-view.md",
    title: "Structured View Internals",
    description:
      "Contributor reference for the ACP subsystem: worker lifecycle and persistence, stuck-turn watchdogs, rate-limit handling, agent profiles, and the security model.",
  },
  {
    source: "docs/development/internals/plugin-system.md",
    dest: "docs/development/internals/plugin-system.md",
    title: "Plugin System Internals",
    description:
      "Code-level design for the plugin system: subprocess JSON-RPC runtime, event bus, contribution registries, and capability model.",
  },
  {
    source: "docs/development/writing-plugins.md",
    dest: "docs/development/writing-plugins.md",
    title: "Writing Plugins",
    description:
      "Build an Agent of Empires plugin end to end: scaffold from the template, declare the manifest, write the JSON-RPC worker, install locally, and publish.",
  },
  {
    source: "docs/sounds.md",
    dest: "docs/sounds.md",
    title: "Sound Effects",
    description:
      "Configure audio feedback for agent state transitions in Agent of Empires.",
  },
  {
    source: "docs/push-notifications.md",
    dest: "docs/push-notifications.md",
    title: "Push Notifications",
    description:
      "Browser and PWA push notifications for Agent of Empires session status changes and structured view approvals.",
  },
  {
    source: "docs/guides/configuration.md",
    dest: "docs/guides/configuration.md",
    title: "Configuration Reference",
    description:
      "Complete configuration reference for Agent of Empires settings, profiles, and repo config.",
  },
  {
    source: "docs/cli/reference.md",
    dest: "docs/cli/reference.md",
    title: "CLI Reference",
    description:
      "Complete command-line reference for the aoe CLI tool.",
  },
  {
    source: "docs/structured-view.md",
    dest: "docs/structured-view.md",
    title: "Structured View",
    description:
      "The web dashboard's default structured view: native rendering of AI agent state via the Agent Client Protocol (ACP). Plan panels, tool-call cards, approval cards, multi-provider support.",
  },
  {
    source: "docs/structured-view/quickstart.md",
    dest: "docs/structured-view/quickstart.md",
    title: "Structured View Quickstart",
    description:
      "The default structured view in one command: the bundled aoe-agent adapter, structured view as the new-session default, Otari account and key setup, and the model id forms.",
  },
  {
    source: "docs/structured-view/interface.md",
    dest: "docs/structured-view/interface.md",
    title: "Structured View Interface",
    description:
      "The TUI and web structured views: keybinds, composer behavior on desktop and touch, queued prompts, and timeline card grouping.",
  },
  {
    source: "docs/structured-view/controls.md",
    dest: "docs/structured-view/controls.md",
    title: "Structured View Modes, Approvals & Model Controls",
    description:
      "Permission modes, YOLO and bypassPermissions, approval cards and notifications, plus the model and reasoning-effort selectors.",
  },
  {
    source: "docs/structured-view/troubleshooting.md",
    dest: "docs/structured-view/troubleshooting.md",
    title: "Structured View Troubleshooting",
    description:
      "A field guide to every structured view failure mode: doctor errors, spawn failures, rate limits, stuck turns, and the watchdog.",
  },
  {
    source: "docs/guides/tool-sessions.md",
    dest: "guides/tool-sessions.md",
    title: "Tool Sessions",
    description:
      "Configure persistent dev-tool sessions (lazygit, yazi, tig, etc.) tied to each agent session's working directory, with hotkey, picker, and command-palette access.",
  },
  {
    source: "docs/api.md",
    dest: "docs/api.md",
    title: "HTTP API Reference",
    description:
      "REST endpoints for driving Agent of Empires sessions from external orchestrators.",
  },
  {
    source: "docs/plugin-api.md",
    dest: "docs/plugin-api.md",
    title: "Plugin API Reference",
    description:
      "Field-by-field reference for the aoe-plugin.toml manifest: identity, capabilities, commands, settings, UI slots, status, screenshots, and runtime.",
  },
  {
    source: "docs/telemetry.md",
    dest: "docs/telemetry.md",
    title: "Telemetry",
    description:
      "How Agent of Empires' anonymous, opt-in usage telemetry works: what is and isn't collected, the DO_NOT_TRACK override, and how to enable or disable it.",
  },
];

function pageUrl(dest) {
  return "/" + dest.replace(/\.md$/, "/").replace(/\/index\/$/, "/");
}

// Every synced docs path → website URL, used for link rewriting.
const URL_MAP = Object.fromEntries(PAGES.map((p) => [p.source, pageUrl(p.dest)]));
// Website URL → raw markdown copy, so llms.txt readers stay on markdown.
const MD_URL_MAP = Object.fromEntries(PAGES.map((p) => [pageUrl(p.dest), `/${p.dest}`]));

const GITHUB_BASE =
  "https://github.com/agent-of-empires/agent-of-empires/blob/main/";

function rewriteLinks(content, sourceDir) {
  // Rewrite markdown links to .md files: [text](target.md) or [text](target.md#anchor)
  content = content.replace(
    /\]\(([^)]+\.md(?:#[^)]*)?)\)/g,
    (_match, link) => {
      if (link.startsWith("http://") || link.startsWith("https://")) {
        return `](${link})`;
      }
      const hashIdx = link.indexOf("#");
      const targetFile = hashIdx >= 0 ? link.slice(0, hashIdx) : link;
      const anchor = hashIdx >= 0 ? link.slice(hashIdx) : "";
      const resolved = join(sourceDir, targetFile)
        .replace(/\\/g, "/")
        .replace(/^\.\//, "");
      const websiteUrl = URL_MAP[resolved];
      if (websiteUrl) {
        return `](${websiteUrl}${anchor})`;
      }
      return `](${GITHUB_BASE}${resolved}${anchor})`;
    }
  );

  // Rewrite HTML href links to .md or .html files (e.g., <a href="installation.html">)
  content = content.replace(
    /href="([^"]+\.(?:md|html)(?:#[^"]*)?)"/g,
    (_match, link) => {
      if (link.startsWith("http://") || link.startsWith("https://")) {
        return `href="${link}"`;
      }
      const hashIdx = link.indexOf("#");
      const targetFile = hashIdx >= 0 ? link.slice(0, hashIdx) : link;
      const anchor = hashIdx >= 0 ? link.slice(hashIdx) : "";
      // Normalize .html to .md for lookup
      const targetMd = targetFile.replace(/\.html$/, ".md");
      const resolved = join(sourceDir, targetMd)
        .replace(/\\/g, "/")
        .replace(/^\.\//, "");
      const websiteUrl = URL_MAP[resolved];
      if (websiteUrl) {
        return `href="${websiteUrl}${anchor}"`;
      }
      return _match;
    }
  );

  // Rewrite relative image/asset paths to absolute (/assets/...).
  // The build copies docs/assets/* to website/public/assets/. Both
  // `assets/foo.png` (used by root-level docs like docs/index.md) and
  // `../assets/foo.png` (used by guides at docs/guides/foo.md) map to
  // the same place, so normalize both to `/assets/`. This catches
  // markdown links, markdown images (![alt](..) contains ](..)), and
  // HTML-less references alike. `(?:\.\.\/)*` handles any depth of
  // parent-directory hops so deeper-nested docs future-proof through.
  content = content.replace(/\]\((?:\.\.\/)*assets\//g, "](/assets/");

  return content;
}

function computeLayoutPath(dest) {
  // Layout is at website/src/layouts/Docs.astro.
  // A page at website/src/pages/guides/foo.md needs ../../layouts/Docs.astro
  // A page at website/src/pages/docs/cli/ref.md needs ../../../layouts/Docs.astro
  const segments = dirname(dest).split("/").filter((s) => s !== ".");
  const depth = segments.length + 1; // +1 to go from pages/ up to src/
  return "../".repeat(depth) + "layouts/Docs.astro";
}

function escapeYaml(str) {
  if (/[:"'\\]/.test(str)) {
    return `"${str.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`;
  }
  return str;
}

console.log("Syncing docs to website...");

const fullDocs = [];
for (const page of PAGES) {
  const sourcePath = join(ROOT, page.source);
  let content = readFileSync(sourcePath, "utf8");

  // Strip the leading # Title line (first non-empty line starting with #)
  content = content.replace(/^# .+\n\n?/, "");

  // Rewrite links
  const sourceDir = dirname(page.source);
  content = rewriteLinks(content, sourceDir);

  // Prepend Astro frontmatter
  const layout = computeLayoutPath(page.dest);
  const frontmatter = [
    "---",
    `layout: ${layout}`,
    `title: ${escapeYaml(page.title)}`,
    `description: ${escapeYaml(page.description)}`,
    "---",
    "",
    "",
  ].join("\n");

  const destPath = join(PAGES_DIR, page.dest);
  mkdirSync(dirname(destPath), { recursive: true });
  writeFileSync(destPath, frontmatter + content);

  const mdContent = content
    .replace(/\]\((\/[^)#\s]*)/g, (m, url) =>
      MD_URL_MAP[url] ? `](${MD_URL_MAP[url]}` : m,
    )
    .replace(/href="(\/[^"#]*)/g, (m, url) =>
      MD_URL_MAP[url] ? `href="${MD_URL_MAP[url]}` : m,
    );
  const markdown = `# ${page.title}\n\n${mdContent.trim()}\n`;
  const publicPath = join(PUBLIC_DIR, page.dest);
  mkdirSync(dirname(publicPath), { recursive: true });
  writeFileSync(publicPath, markdown);
  fullDocs.push(markdown);

  console.log(`  ${page.source} -> ${page.dest}`);
}

const llmsSection = (heading, prefix) =>
  [
    `## ${heading}`,
    "",
    ...PAGES.filter((p) => p.dest.startsWith(prefix)).map(
      (p) => `- [${p.title}](${SITE}/${p.dest}): ${p.description}`,
    ),
  ].join("\n");
const llmsTxt = [
  "# Agent of Empires",
  "",
  "> An AI coding agent orchestrator with the building blocks for your own software factory, on Linux and macOS. It runs agents in tmux, isolates them with git worktrees and container sandboxes, and controls them from a TUI, CLI, or web dashboard.",
  "",
  llmsSection("Docs", "docs/"),
  "",
  llmsSection("Guides", "guides/"),
  "",
].join("\n");
writeFileSync(join(PUBLIC_DIR, "llms.txt"), llmsTxt);
writeFileSync(join(PUBLIC_DIR, "llms-full.txt"), fullDocs.join("\n"));
console.log("  llms.txt, llms-full.txt");

// Verify every synced page appears in docsNav.ts
const navPath = join(__dirname, "..", "src", "data", "docsNav.ts");
const navSource = readFileSync(navPath, "utf8");
const navHrefs = new Set([...navSource.matchAll(/href:\s*"([^"]+)"/g)].map((m) => m[1]));
let missing = 0;
for (const page of PAGES) {
  const url = pageUrl(page.dest);
  if (!navHrefs.has(url)) {
    console.error(`  WARNING: ${url} (from ${page.source}) is not in docsNav.ts`);
    missing++;
  }
}
if (missing > 0) {
  console.error(`\n${missing} page(s) missing from sidebar navigation (website/src/data/docsNav.ts)`);
  process.exit(1);
}

console.log("Done.");
