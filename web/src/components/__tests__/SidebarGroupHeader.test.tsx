// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SidebarGroupHeader } from "../sidebar/SidebarGroupHeader";
import type { SidebarGroup } from "../../lib/sidebarGroups";
import { PluginUiProvider } from "../../lib/pluginUiContext";
import type { PluginUiEntry } from "../../lib/api";
import type { SessionStatus, Workspace } from "../../lib/types";
import { makeSession, makeWorkspace } from "./fixtures";

const { entriesRef } = vi.hoisted(() => ({ entriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({ entries: entriesRef.current, revisions: {}, isRefreshing: false, poke: () => {} }),
}));

const ARCHIVED = { archived_at: "2025-01-02T00:00:00Z" };

function workspace(id: string, statuses: SessionStatus[], sunk?: "archived"): Workspace {
  return makeWorkspace(
    id,
    statuses.map((status, i) => makeSession({ id: `${id}-s${i}`, title: id, status, ...(sunk && ARCHIVED) })),
  );
}
const idle = (n: number) => Array<SessionStatus>(n).fill("Idle");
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

afterEach(cleanup);

describe("SidebarGroupHeader", () => {
  // (case, workspaces, red badge, its tooltip, amber waiting count): Waiting has its own pill.
  it.each([
    [
      "Waiting and Error sessions",
      views(workspace("a", ["Waiting", "Running"]), workspace("b", ["Error"])),
      "1",
      "1 Session has an error",
      "1",
    ],
    [
      "mixed, with two errors",
      views(workspace("a", ["Waiting", "Error"]), workspace("b", ["Error"])),
      "2",
      "2 Sessions have errors",
      "1",
    ],
    ["one Error session", views(workspace("b", ["Error"])), "1", "1 Session has an error", undefined],
    [
      "only Error sessions",
      views(workspace("a", ["Error", "Idle"]), workspace("b", ["Error"])),
      "2",
      "2 Sessions have errors",
      undefined,
    ],
    ["only Waiting sessions", views(workspace("a", ["Waiting", "Waiting"])), undefined, undefined, "2"],
    // An archived Error session counts toward neither.
    [
      "Waiting plus an archived Error",
      views(workspace("a", ["Waiting"]), workspace("arch", ["Error"], "archived")),
      undefined,
      undefined,
      "1",
    ],
    ["nothing needing attention", views(workspace("w1", idle(3))), undefined, undefined, undefined],
    // Sunk wins over Waiting.
    [
      "waiting but archived sessions",
      views(workspace("arch", ["Waiting", "Waiting"], "archived")),
      undefined,
      undefined,
      undefined,
    ],
  ])("attention badges for %s", (_n, workspaces, badge, tooltip, waiting) => {
    renderHeader({ group: group({ workspaces }) });
    expect(text("sidebar-group-attention-badge")).toBe(badge);
    const pill = screen.queryByTestId("sidebar-group-waiting-badge");
    expect(pill?.querySelector(".sr-only")?.textContent).toBe(waiting && `${waiting} waiting for you`);
    // Inside the header's button, so a collapsed group still shows it and names it.
    if (waiting) {
      const button = pill!.closest("button");
      expect(button).not.toBeNull();
      expect(button!.getAttribute("aria-expanded")).not.toBeNull();
      fireEvent.mouseEnter(pill!.parentElement!);
      expect(screen.getByRole("tooltip").textContent).toBe(`${waiting} waiting for you`);
      fireEvent.mouseLeave(pill!.parentElement!);
    }
    if (tooltip) {
      fireEvent.mouseEnter(screen.getByTestId("sidebar-group-attention-badge").parentElement!);
      expect(screen.getByRole("tooltip").textContent).toBe(tooltip);
    }
  });

  it.each([
    ["danger", "1"],
    ["warn", "1"],
    ["info", undefined],
    ["neutral", undefined],
  ])("attention badge for a %s plugin row-column on an idle session is %s (#4446)", (tone, badge) => {
    entriesRef.current = [
      { plugin_id: "gh", slot: "row-column", id: "pr", session_id: "w1-s0", payload: { text: "PR", tone } },
    ];
    try {
      render(
        <PluginUiProvider>
          <SidebarGroupHeader
            group={group({ workspaces: views(workspace("w1", idle(2))) })}
            hasActiveChild={false}
            onClick={() => {}}
            onNewSession={() => {}}
            offline={false}
            rowsId="sidebar-rows-test"
          />
        </PluginUiProvider>,
      );
      expect(text("sidebar-group-attention-badge")).toBe(badge);
    } finally {
      entriesRef.current = [];
    }
  });

  it("shows the owner avatar only for GitHub remotes, and the folder otherwise or once the image fails", () => {
    const folder = () => screen.getByTestId("sidebar-group-icon").querySelector("svg.lucide-folder");
    // (remoteOwnerKey, avatar src); no src means no image, so no request.
    const cases: Array<[string | null, string | null]> = [
      ["octocat@github.com", "https://github.com/octocat.png?size=32"],
      ["acme@gitlab.com", null],
      [null, null],
    ];
    for (const [key, src] of cases) {
      renderHeader({ group: group({ remoteOwnerKey: key }) });
      const img = screen.queryByRole("img");
      expect(img?.getAttribute("src") ?? null, String(key)).toBe(src);
      if (img) {
        expect(img.getAttribute("alt")).toBe("octocat");
        expect(folder()).toBeNull();
        fireEvent.error(img);
        expect(screen.queryByRole("img")).toBeNull();
      }
      expect(folder(), String(key)).not.toBeNull();
      cleanup();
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
});
