// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { SessionResponse, Workspace } from "../../lib/types";
import { buildNestedSidebarGroups } from "../../lib/sidebarGroups";
import { SCRATCH_GROUP_ID, type RepoGroup } from "../../hooks/useRepoGroups";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

type Props = React.ComponentProps<typeof WorkspaceSidebar>;
const noop = () => {};
const PAST = "2026-01-01T00:00:00Z";

/** One worktree whose sessions Groups splits across two groups under the same workspace id. */
const split = (secondPinned: string | null): Workspace =>
  makeWorkspace(
    "w",
    (
      [
        { id: "s1", title: "one", group_path: "alpha" },
        { id: "s2", title: "two", group_path: "beta", pinned_at: secondPinned },
        { id: "s3", title: "three", group_path: "beta" },
      ] satisfies Partial<SessionResponse>[]
    ).map((s) => makeSession({ project_path: "/repo-a", branch: "feature/x", ...s })),
    { projectPath: "/repo-a", branch: "feature/x" },
  );

const sidebar = (ws: Workspace, onNew: Props["onNew"] = noop) => (
  <SessionActionProvider sessions={ws.sessions} runtimeEpoch="boot" observedById={{}} onSessionMutation={noop}>
    <WorkspaceSidebar {...sidebarProps([ws], { onNew })} />
  </SessionActionProvider>
);

/** One group (no `group_path`), so a workspace's sessions stay together and the row expands at two or more. */
const members = (ids: string[], firstPinned: string | null = null): Workspace =>
  makeWorkspace(
    "w",
    ids.map((id, i) =>
      makeSession({
        id,
        title: id,
        project_path: "/repo-a",
        branch: "feature/x",
        group_path: "",
        pinned_at: i === 0 ? firstPinned : null,
      }),
    ),
    { projectPath: "/repo-a", branch: "feature/x" },
  );

const firstExpandedRow = () =>
  within(screen.getByTestId("sidebar-expanded-sessions")).getAllByTestId("sidebar-session-row")[0]!;
const pinMark = (row: HTMLElement) => within(row).queryByTestId("sidebar-pinned-mark");
const pinFirstExpandedRow = async () => {
  fireEvent.contextMenu(firstExpandedRow());
  fireEvent.click(screen.getByTestId("sidebar-context-menu-pin"));
  await vi.waitFor(() => expect(pinMark(firstExpandedRow())).not.toBeNull());
};

beforeEach(() => {
  stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("expanded rows when Groups splits one workspace across groups", () => {
  it("reconciles a pin on a later slice's child, so a later canonical unpin is not masked", async () => {
    const { rerender } = render(sidebar(split(null)));
    // Only the beta slice ([s2, s3]) is expandable; alpha holds s1 alone.
    fireEvent.click(screen.getByTestId("sidebar-group-expand-toggle"));
    expect(pinMark(firstExpandedRow())).toBeNull();

    await pinFirstExpandedRow();

    // The server acknowledges the pin, then someone unpins it elsewhere.
    rerender(sidebar(split(PAST)));
    expect(pinMark(firstExpandedRow())).not.toBeNull();
    rerender(sidebar(split(null)));
    expect(pinMark(firstExpandedRow())).toBeNull();
  });
});

describe("expanded rows when the worktree's membership changes", () => {
  it("keeps reconciling the surviving session while it is alone, so a rejoining sibling does not unmask a stale pin", async () => {
    const { rerender } = render(sidebar(members(["a", "b"])));
    fireEvent.click(screen.getByTestId("sidebar-group-expand-toggle"));
    await pinFirstExpandedRow();

    // The sibling goes away before the pin is acknowledged: 2 -> 1.
    rerender(sidebar(members(["a"])));
    expect(screen.queryByTestId("sidebar-expanded-sessions")).toBeNull();
    // While alone, the pin is acknowledged and then undone elsewhere.
    rerender(sidebar(members(["a"], PAST)));
    rerender(sidebar(members(["a"])));

    // A second session joins: 1 -> 2. The row is still expanded and must show the canonical unpinned state.
    rerender(sidebar(members(["a", "c"])));
    expect(pinMark(firstExpandedRow())).toBeNull();
  });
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

describe("the + on a session group named like the Scratch bucket", () => {
  it("keeps the group prefill", () => {
    const onNew = vi.fn();
    const ws = makeWorkspace(
      "w",
      [makeSession({ id: "s1", title: "one", project_path: "/repo-a", group_path: "__scratch__" })],
      { projectPath: "/repo-a" },
    );
    render(sidebar(ws, onNew));

    fireEvent.click(screen.getByRole("button", { name: "New session in __scratch__" }));
    expect(onNew).toHaveBeenLastCalledWith({ group: "__scratch__" });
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
    const scratchRepoGroup = {
      id: SCRATCH_GROUP_ID,
      repoPath: "",
      displayName: "Scratch",
      remoteOwner: null,
      workspaces: [ws],
      status: "idle",
      collapsed: false,
      registeredProjects: [],
    } as unknown as RepoGroup;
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

describe("opening the wizard without a group", () => {
  it("passes no prefill from the toolbar + and the empty-state button", () => {
    const onNew = vi.fn();
    const one = makeWorkspace("w", [makeSession({ id: "s1", title: "one", project_path: "/repo-a" })], {
      projectPath: "/repo-a",
    });
    const { unmount } = render(sidebar(one, onNew));
    fireEvent.click(screen.getByTestId("sidebar-new-session"));
    expect(onNew).toHaveBeenLastCalledWith();
    unmount();

    onNew.mockClear();
    render(sidebar({ ...one, sessions: [] }, onNew));
    fireEvent.click(within(screen.getByTestId("sidebar-empty-state")).getByRole("button", { name: /New session/ }));
    expect(onNew).toHaveBeenCalledExactlyOnceWith();
  });
});
