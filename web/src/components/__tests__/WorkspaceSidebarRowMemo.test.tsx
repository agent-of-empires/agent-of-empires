// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "@testing-library/react";

vi.mock("../sidebar/rowModel", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../sidebar/rowModel")>();
  return { ...actual, deriveRowModel: vi.fn(actual.deriveRowModel) };
});

import * as rowModel from "../sidebar/rowModel";
import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import { buildSessionGroups } from "../../lib/sidebarGroups";
import type { Workspace } from "../../lib/types";
import { makeSession, makeWorkspace, stubFetch } from "./fixtures";

type Props = React.ComponentProps<typeof WorkspaceSidebar>;
const noop = () => {};
const COUNT = 20;

const workspace = (i: number, title = `row ${i}`): Workspace =>
  makeWorkspace(`w${i}`, [makeSession({ id: `s${i}`, title, project_path: `/repo-${i}`, group_path: "" })], {
    projectPath: `/repo-${i}`,
  });

/** What one poll hands the sidebar: fresh groups and fresh callbacks, as AppContent rebuilds them every render. */
const sidebar = (workspaces: Workspace[]) => (
  <SessionActionProvider
    sessions={workspaces.flatMap((w) => w.sessions)}
    runtimeEpoch="boot"
    observedById={{}}
    onSessionMutation={noop}
  >
    <WorkspaceSidebar
      {...({
        observedById: {},
        runtimeEpoch: "boot",
        onSessionMutation: noop,
        groups: buildSessionGroups(workspaces, {
          idleDecayWindowMs: 60_000,
          sortMode: "lastActivity",
          isCollapsed: () => false,
        }),
        nestedGroups: [],
        orgGroups: [],
        onToggleSubgroup: noop,
        onToggleOrg: noop,
        onToggleOrgRepo: noop,
        onReorderWorkspaces: noop,
        onReorderGroups: noop,
        activeId: null,
        activeSessionId: null,
        open: true,
        onOpenChange: noop,
        onSelect: (...args: unknown[]) => void args,
        onToggleGroup: noop,
        onNew: () => {},
        onCreateSession: noop,
        savedProjects: [],
        onAddProject: noop,
        onEditProject: noop,
        onRemoveProject: noop,
        onSettings: noop,
        sortMode: "lastActivity",
        onSortModeChange: noop,
        pluginSortRef: null,
        onPluginSortChange: noop,
        axis: "group",
        onAxisChange: noop,
      } satisfies Props)}
    />
  </SessionActionProvider>
);

describe("WorkspaceSidebar row memoization", () => {
  beforeEach(() => {
    stubFetch();
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("re-renders only the changed row when groups and callbacks are rebuilt", () => {
    const list = Array.from({ length: COUNT }, (_, i) => workspace(i));
    const { rerender } = render(sidebar(list));
    const derive = vi.mocked(rowModel.deriveRowModel);
    expect(derive.mock.calls.length).toBeGreaterThanOrEqual(COUNT);

    derive.mockClear();
    rerender(sidebar([...list]));
    expect(derive).toHaveBeenCalledTimes(0);

    rerender(sidebar([workspace(0, "renamed"), ...list.slice(1)]));
    expect(derive).toHaveBeenCalledTimes(1);
  });
});
