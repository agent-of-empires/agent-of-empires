// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SidebarGroupHeader } from "../sidebar/SidebarGroupHeader";
import { SidebarCompactContext } from "../../lib/sidebarCompact";
import type { SidebarGroup } from "../../lib/sidebarGroups";
import type { SessionStatus, Workspace } from "../../lib/types";
import { makeSession, makeWorkspace } from "./fixtures";

vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({ entries: [], revisions: {}, isRefreshing: false, poke: () => {} }),
}));

const ARCHIVED = { archived_at: "2025-01-02T00:00:00Z" };

function workspace(id: string, statuses: SessionStatus[], sunk?: "archived"): Workspace {
  return makeWorkspace(
    id,
    statuses.map((status, i) => makeSession({ id: `${id}-s${i}`, title: id, status, ...(sunk && ARCHIVED) })),
  );
}
const idle = (n: number) => Array<SessionStatus>(n).fill("Idle");
const unread = (id: string) =>
  makeWorkspace(id, [makeSession({ id: `${id}-s0`, title: id, status: "Idle", unread: true })]);
const views = (...wss: Workspace[]) => wss.map((w) => ({ key: w.id, workspace: w }));

function group(over: Partial<SidebarGroup> = {}): SidebarGroup {
  return {
    id: "g1",
    kind: "repo",
    displayName: "my-project",
    remoteOwnerKey: null,
    workspaces: views(workspace("w1", idle(3))),
    status: "idle",
    collapsed: false,
    capabilities: { create: "repo" },
    repoPath: "/p",
    registeredProjects: [],
    pinned: false,
    pinnedEmpty: false,
    ...over,
  };
}

function renderHeader(props: Partial<Parameters<typeof SidebarGroupHeader>[0]> = {}) {
  render(
    <SidebarGroupHeader
      group={group()}
      hasActiveChild={false}
      onClick={() => {}}
      onNewSession={() => {}}
      offline={false}
      rowsId="sidebar-rows-test"
      {...props}
    />,
  );
}

const text = (id: string) => screen.queryByTestId(id)?.textContent;

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("SidebarGroupHeader", () => {
  const unreadWaiting = (id: string) =>
    makeWorkspace(id, [
      makeSession({ id: `${id}-s0`, title: id, status: "Waiting", unread: true }),
      makeSession({ id: `${id}-s1`, title: id, status: "Idle", unread: true }),
    ]);
  // (case, workspaces, red error pill, unread count, its colour, its tooltip): one count of unread Sessions,
  // in the waiting colour while one needs you; errors keep their own pill.
  it.each([
    ["unread only", views(unread("u")), undefined, "1", "unread", "1 unread"],
    [
      "one waiting among unread",
      views(unread("u"), workspace("a", ["Waiting", "Running"])),
      undefined,
      "1",
      "waiting",
      "1 unread, 1 needs you",
    ],
    ["two unread, one needs you", views(unreadWaiting("u")), undefined, "2", "waiting", "2 unread, 1 needs you"],
    ["only waiting", views(workspace("a", ["Waiting", "Waiting"])), undefined, undefined, undefined, undefined],
    [
      "an error and a waiting",
      views(workspace("a", ["Waiting", "Error"]), workspace("b", ["Error"])),
      "2",
      undefined,
      undefined,
      undefined,
    ],
    ["one error", views(workspace("b", ["Error"])), "1", undefined, undefined, undefined],
    // Archived Sessions count toward neither.
    [
      "an error plus an archived error",
      views(workspace("a", ["Error"]), workspace("arch", ["Error"], "archived")),
      "1",
      undefined,
      undefined,
      undefined,
    ],
    ["nothing needing attention", views(workspace("w1", idle(3))), undefined, undefined, undefined, undefined],
    [
      "an archived unread row",
      views(
        makeWorkspace("arch", [makeSession({ id: "a-s0", title: "a", status: "Idle", unread: true, ...ARCHIVED })]),
      ),
      undefined,
      undefined,
      undefined,
      undefined,
    ],
  ])("counts for %s", (_n, workspaces, errors, count, tone, tip) => {
    renderHeader({ group: group({ workspaces }) });
    expect(text("sidebar-group-error-badge")).toBe(errors);
    const pill = screen.queryByTestId("sidebar-group-needs-you-badge");
    expect(pill?.querySelector("[data-count]")?.textContent).toBe(count);
    expect(pill?.className.match(/text-status-(waiting|unread)/)?.[1]).toBe(tone);
    // Waiting also shows its status glyph, so it differs by more than colour.
    expect(!!pill?.querySelector("[data-testid=sidebar-group-waiting-mark]")).toBe(tone === "waiting");
    expect(pill?.querySelector(".sr-only")?.textContent).toBe(tip);
    if (!pill) return;
    // Inside the header's button, so a collapsed group still shows it and names it.
    expect(pill.closest("button")?.getAttribute("aria-expanded")).not.toBeNull();
    fireEvent.mouseEnter(pill.parentElement!);
    expect(screen.getByRole("tooltip").textContent).toBe(tip);
  });

  it("keeps the Waiting glyph in the compact rail, where the counts drop their dots", () => {
    render(
      <SidebarCompactContext.Provider value>
        <SidebarGroupHeader
          group={group({ workspaces: views(unreadWaiting("u")) })}
          hasActiveChild={false}
          onClick={() => {}}
          onNewSession={() => {}}
          offline={false}
          rowsId="sidebar-rows-test"
        />
      </SidebarCompactContext.Provider>,
    );
    const pill = screen.getByTestId("sidebar-group-needs-you-badge");
    expect([
      !!pill.querySelector("[data-testid=sidebar-group-waiting-mark]"),
      !!pill.querySelector(".rounded-full"),
    ]).toEqual([true, false]);
  });

  it("animates the Waiting glyph in the count, as rows do", () => {
    vi.useFakeTimers();
    vi.stubGlobal("matchMedia", (media: string) => ({
      matches: false,
      media,
      addEventListener() {},
      removeEventListener() {},
    }));
    try {
      renderHeader({ group: group({ workspaces: views(unreadWaiting("u")) }) });
      const mark = screen.getByTestId("sidebar-group-waiting-mark");
      const seen = new Set<string | null>();
      for (let i = 0; i < 20; i++) {
        seen.add(mark.textContent);
        act(() => void vi.advanceTimersByTime(100));
      }
      expect(seen.size).toBeGreaterThan(1);
    } finally {
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("offers 'Edit settings' for the synthetic Scratch group despite capabilities.create being 'generic'", () => {
    const onEditProjectSettings = vi.fn();
    renderHeader({
      group: group({ id: "__scratch__", capabilities: { create: "generic" } }),
      onEditProject: onEditProjectSettings,
    });

    fireEvent.contextMenu(screen.getByTestId("sidebar-group-header"));
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-settings"));
    expect(onEditProjectSettings).toHaveBeenCalledWith(expect.objectContaining({ id: "__scratch__" }));
  });

  // iOS Safari raises no contextmenu on a hold.
  it("opens its menu on a hold without folding the Group, and folds it again on the next key press", () => {
    vi.useFakeTimers();
    const onClick = vi.fn();
    const onToggleHidden = vi.fn();
    renderHeader({ group: group({ kind: "sessionGroup", groupPath: "old" }), onClick, onToggleHidden });
    const button = screen.getByTestId("sidebar-group-header").querySelector<HTMLElement>("button[aria-expanded]")!;
    fireEvent.touchStart(button, { touches: [{ clientX: 10, clientY: 10 }] });
    act(() => vi.advanceTimersByTime(500));
    fireEvent.touchEnd(button);
    fireEvent.click(button);
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-hide"));
    expect(onClick).not.toHaveBeenCalled();
    expect(onToggleHidden).toHaveBeenCalledOnce();

    fireEvent.keyDown(button, { key: "Enter" });
    fireEvent.click(button);
    expect(onClick).toHaveBeenCalledOnce();
  });
});
