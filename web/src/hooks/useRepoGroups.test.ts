// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";

import { useRepoGroups, MULTI_REPO_GROUP_ID, SCRATCH_GROUP_ID } from "./useRepoGroups";
import type { SessionResponse, Workspace } from "../lib/types";
import type { SidebarSort } from "../lib/sidebarView";
import { session, workspace } from "./__tests__/fixtures";

const multiRepos = [
  { name: "repo-a", source_path: "/repo-a", branch: "main" },
  { name: "repo-b", source_path: "/repo-b", branch: "main" },
];

/** A single-session workspace; `path` defaults to `/<id's repo letter>`-style repo paths. */
const ws = (id: string, path: string, over: Partial<SessionResponse> = {}) =>
  workspace(id, path, [session({ id: `s-${id}`, project_path: path, group_path: path, ...over })]);
const multi = (id = "multi") => ws(id, "/repo-a", { workspace_repos: multiRepos });
const scratch = (id: string) => ws(id, `/home/u/.agent-of-empires/scratch/${id}`, { scratch: true });

function groupsOf(
  workspaces: Workspace[],
  sort: SidebarSort = "custom",
  workspaceOrdering = workspaces.map((w) => w.id),
  repositoryOrder: string[] = [],
) {
  return renderHook(() => useRepoGroups(workspaces, { sort, workspaceOrdering, repositoryOrder }));
}

beforeEach(() => localStorage.clear());

describe("useRepoGroups grouping", () => {
  it("groups single-repo workspaces by projectPath and pins multi-repo then scratch to the bottom", () => {
    const { groups } = groupsOf([
      ws("a1", "/repo-a"),
      ws("a2", "/repo-a"),
      ws("b1", "/repo-b"),
      multi(),
      scratch("sc1"),
      scratch("sc2"),
    ]).result.current;
    expect(groups.map((g) => [g.id, g.workspaces.map((w) => w.id)])).toEqual([
      ["/repo-a", ["a1", "a2"]],
      ["/repo-b", ["b1"]],
      [MULTI_REPO_GROUP_ID, ["multi"]],
      [SCRATCH_GROUP_ID, ["sc1", "sc2"]],
    ]);
    expect(groups[3]!.displayName).toBe("Scratch");
  });
});
