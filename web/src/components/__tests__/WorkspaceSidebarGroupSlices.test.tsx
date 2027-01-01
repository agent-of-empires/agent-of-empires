// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { RepoGroup, Workspace } from "../../lib/types";
import { buildNestedSidebarGroups } from "../../lib/sidebarGroups";
import { SCRATCH_GROUP_ID } from "../../hooks/useRepoGroups";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

type Props = React.ComponentProps<typeof WorkspaceSidebar>;
const noop = () => {};

const sidebar = (ws: Workspace, onNew: Props["onNew"] = noop) => (
  <SessionActionProvider sessions={ws.sessions} runtimeEpoch="boot" observedById={{}} onSessionMutation={noop}>
    <WorkspaceSidebar {...sidebarProps([ws], { onNew })} />
  </SessionActionProvider>
);

beforeEach(() => {
  stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("the + on a group header", () => {
  it("opens the wizard with that group, and with nothing for Ungrouped", () => {
    const onNew = vi.fn();
    const ws = makeWorkspace(
      "w",
      [
        makeSession({ id: "s1", title: "one", project_path: "/repo-a", group_path: "alpha" }),
        makeSession({ id: "s2", title: "two", project_path: "/repo-a", group_path: "" }),
      ],
      { projectPath: "/repo-a" },
    );
    render(sidebar(ws, onNew));

    fireEvent.click(screen.getByRole("button", { name: "New session in alpha" }));
    expect(onNew).toHaveBeenLastCalledWith({ group: "alpha" });

    fireEvent.click(screen.getByRole("button", { name: "New session in Ungrouped" }));
    expect(onNew).toHaveBeenLastCalledWith();
  });
});

describe("the + on the Scratch header", () => {
  it("opens the wizard in scratch mode", () => {
    const onNew = vi.fn();
    const ws = makeWorkspace(
      "w",
      [makeSession({ id: "s1", title: "one", project_path: "/app/scratch/s1", scratch: true })],
      { projectPath: "/app/scratch/s1" },
    );
    const scratchRepoGroup: RepoGroup = {
      id: SCRATCH_GROUP_ID,
      repoPath: "",
      displayName: "Scratch",
      remoteOwner: null,
      remoteOwnerKey: null,
      workspaces: [ws],
      status: "idle",
      collapsed: false,
      registeredProjects: [],
    };
    render(
      <SessionActionProvider sessions={ws.sessions} runtimeEpoch="boot" observedById={{}} onSessionMutation={noop}>
        <WorkspaceSidebar
          {...sidebarProps([ws], {
            onNew,
            groupBy: "project",
            nestedGroups: buildNestedSidebarGroups([scratchRepoGroup], {
              idleDecayWindowMs: 60_000,
              compareWorkspace: () => 0,
              isSubgroupCollapsed: () => false,
            }),
          })}
        />
      </SessionActionProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: "New session in Scratch" }));
    expect(onNew).toHaveBeenLastCalledWith({ scratch: true });
  });
});
