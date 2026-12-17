import { describe, expect, it } from "vitest";

import { collectRecentProjects, mergeRecentProjects, splitSavedAndRecent } from "../steps/projectPicker";
import type { RecentProjectEntry } from "../../../lib/api";
import type { ProjectInfo } from "../../../lib/types";
import { mockSession } from "./fixtures";

const persisted = (path: string, last_used_at: string): RecentProjectEntry => ({
  path,
  display_name: "",
  tool: "claude",
  last_used_at,
});
const saved = (path: string): ProjectInfo => ({ name: "p", path, scope: "global", pinned: false }) as ProjectInfo;

describe("mergeRecentProjects", () => {
  it("lets session-derived entries win on a normalized-path collision", () => {
    const live = collectRecentProjects([
      mockSession({ project_path: "/repo/frontend", last_accessed_at: "2025-09-05T00:00:00Z" }),
    ]);
    const merged = mergeRecentProjects(live, [persisted("/repo/frontend/", "2025-01-01T00:00:00+00:00")]);
    expect(merged).toMatchObject([{ sessionCount: 1, lastAccessedAt: "2025-09-05T00:00:00Z" }]);
  });
});

describe("splitSavedAndRecent", () => {
  const recent = (path: string) => ({
    path,
    displayName: path,
    lastAccessedAt: null,
    tool: "claude",
    sessionCount: 1,
  });

  it("drops recents that are saved, matching across trailing slashes, and returns saved untouched", () => {
    const savedList = [saved("/repo/alpha/"), saved("/b")];
    const out = splitSavedAndRecent(savedList, [recent("/repo/alpha"), recent("/repo/beta")]);
    expect(out.saved).toBe(savedList);
    expect(out.recent.map((r) => r.path)).toEqual(["/repo/beta"]);
  });
});
