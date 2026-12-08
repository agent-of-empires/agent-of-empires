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
import type { Workspace } from "../../lib/types";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

const noop = () => {};
const COUNT = 20;
// Stable in the app; every other callback is rebuilt per render.
const onSessionMutation = () => {};
const onCreateSession = () => {};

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
      {...sidebarProps(workspaces, { onSelect: (...args: unknown[]) => void args, onSessionMutation, onCreateSession })}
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

  it("keeps the rows of an untouched Group when a worktree spanning Groups is rebuilt", () => {
    const sessions = [
      makeSession({ id: "a1", title: "a1", project_path: "/repo", group_path: "A" }),
      makeSession({ id: "a2", title: "a2", project_path: "/repo", group_path: "A" }),
      makeSession({ id: "b1", title: "b1", project_path: "/repo", group_path: "B" }),
      makeSession({ id: "b2", title: "b2", project_path: "/repo", group_path: "B" }),
    ];
    const { rerender } = render(sidebar([makeWorkspace("w", sessions, { projectPath: "/repo" })]));
    const derive = vi.mocked(rowModel.deriveRowModel);

    derive.mockClear();
    const changed = { ...sessions[0]!, title: "renamed" };
    rerender(
      sidebar([makeWorkspace("w", [changed, ...sessions.slice(1)], { projectPath: "/repo", agents: ["claude"] })]),
    );
    expect(derive).toHaveBeenCalledTimes(1);
  });
});
