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

// The waiting colour means a Session or a plugin page needs you; a plain warning takes `status-warning`. Plugin tones keep theirs.
// Counted per file, so a new use in a file already listed fails too.
it("keeps the waiting colour to the uses that show what needs you", () => {
  const uses = Object.fromEntries(
    sources()
      .map((path) => [relative(WEB_SRC, path), readFileSync(path, "utf8").split("status-waiting").length - 1] as const)
      .filter(([, count]) => count > 0),
  );
  expect(uses).toEqual({
    "components/CornerCount.tsx": 1,
    "components/Dashboard.tsx": 1,
    "components/TopBar.tsx": 4,
    "components/acp/BackgroundAgentsPanel.tsx": 1,
    "components/acp/NeedsYouBar.tsx": 1,
    "components/acp/subagents/SubagentDetail.tsx": 1,
    "components/plugin/PluginPageButtons.tsx": 6,
    "components/plugin/TopBarPluginStrip.tsx": 3,
    "components/plugin/paneBlocks.tsx": 3,
    "components/sidebar/SessionRow.tsx": 1,
    "components/sidebar/SidebarGroupHeader.tsx": 2,
    "index.css": 11,
    "lib/pluginUi.ts": 2,
    "lib/session.ts": 2,
    "lib/sessionRowChrome.ts": 3,
    "lib/statusLegend.ts": 1,
    "lib/theme.ts": 5,
  });
});
