// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen } from "@testing-library/react";

import type { RowBulkApi } from "../sidebar/types";
import { makeSession, makeWorkspace, renderRow, stubFetch } from "./fixtures";

const expand = () => fireEvent.click(screen.getByTestId("sidebar-group-expand-toggle"));
const rows = () => screen.getAllByTestId("sidebar-session-row");

beforeEach(() => {
  stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("expanding a shared-worktree row into its sessions", () => {
  it("expands into one full, indented row per session and collapses back", () => {
    renderRow(
      makeWorkspace("w", [
        makeSession({ id: "s1", title: "first" }),
        makeSession({ id: "s2", title: "second", status: "Running" }),
      ]),
    );
    expect(rows()).toHaveLength(1);

    const toggle = screen.getByTestId("sidebar-group-expand-toggle");
    expect(toggle.textContent).toContain("2");
    fireEvent.click(toggle);

    expect(rows()).toHaveLength(3);
    expect(rows()[1]!.textContent).toContain("first");
    expect(rows()[2]!.textContent).toContain("second");
    // The group header keeps its own padding; its children get the indented row's.
    expect(rows()[0]!.className).not.toContain("pl-5");
    expect(rows()[1]!.className).toContain("pl-5");
    expect(rows()[2]!.className).toContain("pl-5");

    expand();
    expect(rows()).toHaveLength(1);
  });

  it("navigates to the specific sibling clicked, not the group's default session", () => {
    const onActivate = vi.fn();
    renderRow(makeWorkspace("w", [makeSession({ id: "s1" }), makeSession({ id: "s2" })]), { onActivate });
    expand();

    fireEvent.click(rows()[2]!);
    expect(onActivate).toHaveBeenCalledTimes(1);
    expect(onActivate.mock.calls[0]![0]).toBe("w");
    expect(onActivate.mock.calls[0]![2]).toBe("s2");
  });

  it("gives a sibling row its own context menu, scoped to just that session", () => {
    const onStop = vi.fn();
    renderRow(
      makeWorkspace("w", [
        makeSession({ id: "s1", title: "first", status: "Stopped" }),
        makeSession({ id: "s2", title: "second", status: "Running" }),
      ]),
      { onStop },
    );
    expand();
    fireEvent.contextMenu(rows()[2]!);

    // A single-session row has exactly one target, so Stop runs directly with no sibling disclosure.
    expect(screen.queryByTestId("sidebar-context-menu-stop-target")).toBeNull();
    fireEvent.click(screen.getByTestId("sidebar-context-menu-stop"));
    expect(onStop).toHaveBeenCalledTimes(1);
    expect(onStop).toHaveBeenCalledWith("s2");
  });

  it("never consults the group's selection for a sibling's menu", () => {
    const bulkApi: RowBulkApi = {
      prepareScope: vi.fn(() => ({ kind: "single" as const })),
      pin: vi.fn(),
      archive: vi.fn(),
      snooze: vi.fn(),
    };
    renderRow(makeWorkspace("w", [makeSession({ id: "s1" }), makeSession({ id: "s2" })]), { bulkApi });
    expand();

    fireEvent.contextMenu(rows()[0]!);
    expect(bulkApi.prepareScope).toHaveBeenCalledTimes(1);
    expect(bulkApi.prepareScope).toHaveBeenCalledWith("w");

    fireEvent.contextMenu(rows()[2]!);
    expect(bulkApi.prepareScope).toHaveBeenCalledTimes(1);
  });
});
