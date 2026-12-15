// @vitest-environment jsdom
// Drag-release click suppression is timing dependent in a browser, so it is pinned here via `isDragging`.

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SidebarGroupHeader } from "../sidebar/SidebarGroupHeader";
import type { SidebarGroup } from "../../lib/sidebarGroups";
import { MARK_MEANING, meaningText } from "../../lib/sidebarMarks";
import { PluginUiProvider } from "../../lib/pluginUiContext";
import type { PluginUiEntry } from "../../lib/api";
import type { SessionStatus, Workspace } from "../../lib/types";
import { appEscape, makeSession, makeWorkspace } from "./fixtures";

const { entriesRef } = vi.hoisted(() => ({ entriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({ entries: entriesRef.current, revisions: {}, isRefreshing: false, poke: () => {} }),
}));

type Sunk = "archived" | "snoozed";
const SUNK = { archived: { archived_at: "2025-01-02T00:00:00Z" }, snoozed: { snoozed_until: "2099-01-01T00:00:00Z" } };

function workspace(id: string, statuses: SessionStatus[], sunk?: Sunk): Workspace {
  return makeWorkspace(
    id,
    statuses.map((status, i) => makeSession({ id: `${id}-s${i}`, title: id, status, ...(sunk && SUNK[sunk]) })),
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

const dragHandle = () => ({
  setActivatorNodeRef: () => {},
  attributes: {},
  listeners: {},
});

function renderHeader(props: Partial<Parameters<typeof SidebarGroupHeader>[0]> = {}) {
  const onClick = vi.fn();
  const onNewSession = vi.fn();
  const ui = (p: typeof props) => (
    <SidebarGroupHeader
      group={group()}
      hasActiveChild={false}
      onClick={onClick}
      onNewSession={onNewSession}
      offline={false}
      rowsId="sidebar-rows-test"
      {...p}
    />
  );
  const { rerender } = render(ui(props));
  return { onClick, onNewSession, rerender: (p: typeof props) => rerender(ui(p)) };
}

const text = (id: string) => screen.queryByTestId(id)?.textContent;

afterEach(cleanup);

describe("SidebarGroupHeader", () => {
  const withArchivedSibling = makeWorkspace("sib", [
    makeSession({ id: "sib-live", title: "sib" }),
    makeSession({ id: "sib-arch", title: "sib", ...SUNK.archived }),
  ]);
  const waiting = (s: { status: SessionStatus }) => s.status === "Waiting";
  it.each([
    [
      "two live workspaces of 2 and 3 Sessions",
      "(5)",
      views(workspace("a", idle(2)), workspace("b", idle(3))),
      undefined,
    ],
    // An expanded row lists a live Session's archived sibling, so the count does too.
    ["a live Session and its archived sibling", "(2)", views(withArchivedSibling), undefined],
    // Sunk rows render in the footer, so they are not counted (#2372).
    [
      "live plus sunk",
      "(1)",
      views(workspace("live", idle(1)), workspace("arch", idle(1), "archived"), workspace("zz", idle(1), "snoozed")),
      undefined,
    ],
    ["only the Sessions countSession accepts", "(1)", views(workspace("mix", ["Waiting", "Idle"])), waiting],
  ])("counts %s as %s while folded, and nothing while open", (_n, count, workspaces, countSession) => {
    const { rerender } = renderHeader({ group: group({ workspaces, collapsed: true }), countSession });
    expect(text("sidebar-group-session-count")).toBe(count);
    rerender({ group: group({ workspaces }), countSession });
    expect(text("sidebar-group-session-count")).toBeUndefined();
  });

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

  it("a filter hides a waiting Session from both pills", () => {
    const workspaces = views(workspace("a", ["Waiting"]), workspace("b", ["Error"]));
    renderHeader({ group: group({ workspaces }), rows: workspaces.slice(1) });
    expect(text("sidebar-group-attention-badge"), "a filter hides a waiting Session from both pills").toBe("1");
    expect(screen.queryByTestId("sidebar-group-waiting-badge")).toBeNull();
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

  it("is one disclosure button that controls its rows and names its menu shortcut", () => {
    const { rerender } = renderHeader({ onPin: vi.fn() });
    const header = screen.getByTestId("sidebar-group-header");
    const button = header.querySelector("button[aria-expanded]")!;
    expect(header.hasAttribute("tabindex")).toBe(false);
    expect(header.getAttribute("aria-haspopup")).toBeNull();
    expect(button.getAttribute("aria-expanded")).toBe("true");
    expect(button.getAttribute("aria-controls")).toBe("sidebar-rows-test");
    expect(button.getAttribute("aria-keyshortcuts")).toBe("Shift+F10");
    rerender({ onPin: vi.fn(), group: group({ collapsed: true }) });
    expect(button.getAttribute("aria-expanded")).toBe("false");
    // With nothing to offer there is no menu to announce.
    rerender({ group: group() });
    expect(button.getAttribute("aria-keyshortcuts")).toBeNull();
  });

  it("returns focus to the header after a menu action that keeps it, but not after settings", () => {
    // (menu item, props, focus back on the header button)
    const cases: [string, Partial<Parameters<typeof SidebarGroupHeader>[0]>, boolean][] = [
      ["sidebar-group-context-menu-pin", { onPin: vi.fn() }, true],
      ["sidebar-group-context-menu-archive-all", { onArchiveAll: vi.fn() }, true],
      ["sidebar-group-context-menu-settings", { onEditProject: vi.fn(), group: group({ id: "__scratch__" }) }, false],
    ];
    for (const [item, props, toHeader] of cases) {
      renderHeader(props);
      const button = screen.getByTestId("sidebar-group-header").querySelector<HTMLElement>("button[aria-expanded]")!;
      button.focus();
      fireEvent.keyDown(button, { key: "F10", shiftKey: true });
      const action = screen.getByTestId(item);
      // Keyboard activation of a menu button is a click on the focused item.
      action.focus();
      fireEvent.click(action);
      expect(document.activeElement === button, item).toBe(toHeader);
      cleanup();
    }
  });

  it("marks a header that is a registered Project, and a pinned one more strongly", () => {
    const project = { name: "my-project", path: "/p", scope: "global" as const };
    // (group, marker shown, its accessible name, its tooltip)
    const cases: [Partial<SidebarGroup>, string | null, string | null, string | null][] = [
      [{}, null, null, null],
      [{ registeredProjects: [project] }, "sidebar-group-project-marker", "Project", meaningText(MARK_MEANING.project)],
      [
        { registeredProjects: [{ ...project, pinned: true }], pinned: true },
        "sidebar-group-pinned-marker",
        "Pinned project",
        meaningText(MARK_MEANING.pinnedProject),
      ],
    ];
    for (const [over, testId, name, tip] of cases) {
      renderHeader({ group: group(over) });
      const markers = ["sidebar-group-project-marker", "sidebar-group-pinned-marker"].filter((id) =>
        screen.queryByTestId(id),
      );
      expect(markers, JSON.stringify(over)).toEqual(testId ? [testId] : []);
      if (name) {
        // A Tooltip, shared with the legend, explains the mark; no `title` duplicates it.
        const mark = screen.getByRole("img", { name });
        expect(mark.hasAttribute("title")).toBe(false);
        fireEvent.mouseEnter(mark.parentElement!);
        expect(screen.getByRole("tooltip").textContent).toBe(tip);
      }
      cleanup();
    }
  });

  it("marks the header draggable only with a drag handle", () => {
    const { rerender } = renderHeader({ dragHandle: dragHandle() });
    expect(screen.getByTestId("sidebar-group-header").getAttribute("data-draggable")).toBe("true");
    rerender({});
    expect(screen.getByTestId("sidebar-group-header").getAttribute("data-draggable")).toBeNull();
  });

  it("keeps Escape in its open menu to the menu", () => {
    const onEscape = appEscape();
    renderHeader({ onPin: vi.fn() });
    fireEvent.contextMenu(screen.getByTestId("sidebar-group-header"));
    fireEvent.keyDown(screen.getByTestId("sidebar-group-context-menu-pin"), { key: "Escape" });
    expect(screen.queryByTestId("sidebar-group-context-menu")).toBeNull();
    expect(onEscape).not.toHaveBeenCalled();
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

  it("hides 'Edit settings' for an ordinary unregistered repo group ('generic' create, no repoPath match)", () => {
    renderHeader({
      group: group({ id: "other", capabilities: { create: "generic" } }),
      onEditProject: vi.fn(),
    });

    fireEvent.contextMenu(screen.getByTestId("sidebar-group-header"));
    expect(screen.queryByTestId("sidebar-group-context-menu-settings")).toBeNull();
  });
});
