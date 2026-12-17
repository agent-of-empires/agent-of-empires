// @vitest-environment node
//
// Unit tests for the registry merge that brings the TUI's project-pin
// feature to the web sidebar (#2047): populated repo groups gain their
// registry entries, and registered repos with no live group are appended as
// pinned-but-empty headers, deduped by normalized path.

import { describe, expect, it } from "vitest";

import { mergeRegisteredProjects, unpinnedSavedProjects } from "../registeredProjects";
import type { ProjectInfo, RepoGroup, Workspace } from "../types";

function workspace(repoPath: string): Workspace {
  return {
    id: `${repoPath}::w`,
    branch: null,
    projectPath: repoPath,
    displayName: "w",
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions: [],
  };
}

function repoGroup(repoPath: string, over: Partial<RepoGroup> = {}): RepoGroup {
  return {
    id: repoPath,
    repoPath,
    displayName: repoPath.split("/").pop() ?? repoPath,
    remoteOwner: null,
    workspaces: [workspace(repoPath)],
    status: "idle",
    collapsed: false,
    registeredProjects: [],
    ...over,
  };
}

function project(path: string, over: Partial<ProjectInfo> = {}): ProjectInfo {
  return { name: path.split("/").pop() ?? path, path, scope: "global", pinned: true, ...over };
}

const summary = (groups: RepoGroup[]) =>
  groups.map((g) => [g.repoPath, g.workspaces.length, g.registeredProjects.map((p) => p.scope)]);

describe("mergeRegisteredProjects", () => {
  it.each<[string, RepoGroup[], ProjectInfo[], unknown[]]>([
    [
      "attaches to a matching populated group",
      [repoGroup("/work/alpha")],
      [project("/work/alpha")],
      [["/work/alpha", 1, ["global"]]],
    ],
    [
      "matches across a trailing slash",
      [repoGroup("/work/alpha")],
      [project("/work/alpha/")],
      [["/work/alpha", 1, ["global"]]],
    ],
    ["appends an empty group for a pinned repo", [], [project("/work/beta")], [["/work/beta", 0, ["global"]]]],
    ["appends nothing for an unpinned repo", [], [project("/work/saved", { pinned: false })], []],
    [
      "appends when any registration is pinned, collapsing scopes",
      [],
      [project("/work/beta", { pinned: false }), project("/work/beta", { scope: "profile" })],
      [["/work/beta", 0, ["global", "profile"]]],
    ],
    [
      "attaches an unpinned entry to a populated group",
      [repoGroup("/work/alpha")],
      [project("/work/alpha", { pinned: false })],
      [["/work/alpha", 1, ["global"]]],
    ],
    [
      "leaves an unregistered repo untouched",
      [repoGroup("/work/gamma")],
      [project("/work/beta")],
      [
        ["/work/gamma", 1, []],
        ["/work/beta", 0, ["global"]],
      ],
    ],
  ])("%s", (_name, groups, projects, expected) => {
    expect(summary(mergeRegisteredProjects(groups, projects))).toEqual(expected);
  });
});

describe("unpinnedSavedProjects (#2212)", () => {
  const unpinned = (path: string, scope: ProjectInfo["scope"] = "global") => project(path, { pinned: false, scope });
  const allSunk = repoGroup("/work/alpha", {
    workspaces: [
      {
        ...workspace("/work/alpha"),
        sessions: [{ archived_at: "2026-01-01T00:00:00Z" } as Workspace["sessions"][number]],
      },
    ],
  });

  it.each<[string, RepoGroup[], ProjectInfo[], unknown[]]>([
    ["includes an unpinned project without a group", [], [unpinned("/work/saved")], [["/work/saved", 0, ["global"]]]],
    ["excludes a pinned project", [], [project("/work/pinned")], []],
    ["excludes a project with a live session", [repoGroup("/work/alpha")], [unpinned("/work/alpha")], []],
    [
      "includes a project whose sessions are all sunk",
      [allSunk],
      [unpinned("/work/alpha")],
      [["/work/alpha", 0, ["global"]]],
    ],
    [
      "collapses scopes and sorts by name",
      [],
      [unpinned("/work/zeta"), unpinned("/work/alpha"), unpinned("/work/alpha", "profile")],
      [
        ["/work/alpha", 0, ["global", "profile"]],
        ["/work/zeta", 0, ["global"]],
      ],
    ],
  ])("%s", (_name, groups, projects, expected) => {
    expect(summary(unpinnedSavedProjects(groups, projects))).toEqual(expected);
  });
});
