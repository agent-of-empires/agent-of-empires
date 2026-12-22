import { readdirSync, readFileSync } from "node:fs";
import { join, relative } from "node:path";
import { expect, it } from "vitest";

const WEB_SRC = join(import.meta.dirname, "..", "..");

function sources(dir = WEB_SRC): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) return entry.name === "__tests__" ? [] : sources(path);
    return /\.(tsx?|css)$/.test(entry.name) && !/\.(test|spec)\.tsx?$/.test(entry.name) ? [path] : [];
  });
}

// The waiting colour means a Session needs you; a plain warning takes `status-warning`. The running and draft dots
// and the plugin tones wait on #7679's answers.
it("keeps the waiting colour to the files that show a Session needing you", () => {
  const users = sources()
    .filter((path) => readFileSync(path, "utf8").includes("status-waiting"))
    .map((path) => relative(WEB_SRC, path))
    .sort();
  expect(users).toEqual([
    "components/Dashboard.tsx",
    "components/MobileTerminalToolbar.tsx",
    "components/TerminalTypingBar.tsx",
    "components/TopBar.tsx",
    "components/acp/BackgroundAgentsPanel.tsx",
    "components/acp/BackgroundShells.tsx",
    "components/acp/NeedsYouBar.tsx",
    "components/acp/subagents/ActivitySection.tsx",
    "components/acp/subagents/SubagentDetail.tsx",
    "components/plugin/paneBlocks.tsx",
    "components/sidebar/HiddenSection.tsx",
    "components/sidebar/SessionRow.tsx",
    "components/sidebar/SidebarGroupHeader.tsx",
    "index.css",
    "lib/pluginUi.ts",
    "lib/session.ts",
    "lib/sessionRowChrome.ts",
  ]);
});
