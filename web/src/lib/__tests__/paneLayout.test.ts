// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { fileDraftKey, registerFileEditor, setFileDraft } from "../fileEditGuard";

import {
  addTerminal,
  dockTabs,
  isDockCollapsed,
  placeTab,
  sweepOrphanPaneLayouts,
  terminalPlacements,
  usePagePanel,
  usePaneLayout,
  type AutoPane,
  type DockLayout,
} from "../paneLayout";

beforeEach(() => localStorage.clear());
afterEach(() => localStorage.clear());

function emptyLayout(): DockLayout {
  return { right: [], bottom: [], nextTerminalIndex: 1, closedPlugins: [], collapsed: { right: false, bottom: false } };
}

/** Right-dock tabs `right`, bottom-dock tabs `bottom`, each dock's first tab active. */
function layout(right: string[], bottom: string[] = []): DockLayout {
  const group = (tabs: string[]) => (tabs.length ? [{ tabs: [...tabs], active: tabs[0]! }] : []);
  return { ...emptyLayout(), right: group(right), bottom: group(bottom) };
}
const groups = (l: DockLayout) => l.right.map((g) => [g.tabs, g.active]);
const docks = (l: DockLayout) => [dockTabs(l, "right"), dockTabs(l, "bottom")];

describe("pane layout pure ops", () => {
  it("addTerminal allocates a monotonic index", () => {
    const a = addTerminal(emptyLayout(), "right", "s1");
    const b = addTerminal(a.layout, "right", "s1");
    // A shell the Daemon already sees alive is skipped.
    const c = addTerminal(b.layout, "right", "s1", 6);
    expect([a.tabId, b.tabId, c.tabId, c.layout.nextTerminalIndex]).toEqual([
      "terminal:s1:1",
      "terminal:s1:2",
      "terminal:s1:6",
      7,
    ]);
  });
});

const CLOSED = { diff: false, terminal: false };
const OPEN = { diff: true, terminal: true };
const V3_KEY = "aoe-pane-layout-v3";
const V4_KEY = "aoe-pane-layout-v4";
const persistV3 = (sessions: Record<string, unknown>) =>
  localStorage.setItem(V3_KEY, JSON.stringify({ version: 3, sessions }));
const saved = () => JSON.parse(localStorage.getItem(V4_KEY) ?? "{}");
const savedSessions = () => Object.keys(saved().sessions ?? {});
const NO_PLUGINS: AutoPane[] = [];

describe("usePaneLayout persistence", () => {
  const hook = (session = "s1", prefs = CLOSED) =>
    renderHook(() => usePaneLayout(session, false, prefs, NO_PLUGINS)).result;
  const persistGroups = (
    right: { tabs: string[]; active: string }[],
    bottom: { tabs: string[]; active: string }[] = [],
  ) => persistV3({ s1: { right, bottom, nextTerminalIndex: 1, closedPlugins: [] } });

  it("shares terminal tabs across Sessions, keeps collapse state per Session, and persists both", () => {
    const result = hook();
    act(() => result.current.addTerminal("right"));
    act(() => result.current.setDockCollapsed("right", true));
    const other = hook("s2").current.layout;
    expect([dockTabs(other, "right").includes("terminal:s1:1"), isDockCollapsed(other, "right")]).toEqual([
      true,
      false,
    ]);
    const reloaded = hook().current.layout;
    expect([dockTabs(reloaded, "right").includes("terminal:s1:1"), isDockCollapsed(reloaded, "right")]).toEqual([
      true,
      true,
    ]);
  });

  it("finishes a deferred close with the derivation of the Session that started it", async () => {
    const { result, rerender } = renderHook(
      ({ session, outside }) => usePaneLayout(session, outside, OPEN, NO_PLUGINS),
      { initialProps: { session: "s1", outside: false } },
    );
    let finish!: (ok: boolean) => void;
    act(() => result.current.closeTab("terminal:s1:0", () => new Promise((r) => (finish = r))));
    rerender({ session: "s2", outside: true });
    await act(async () => finish(true));
    expect(saved().sessions.s1.right[0].tabs).toEqual(["diff"]);
  });

  it("sweeps saved layouts of sessions that are gone, keeping the live ones in view", () => {
    persistGroups([{ tabs: ["terminal:s1:0"], active: "terminal:s1:0" }]);
    const result = hook("s1", OPEN);
    const other = hook("s2");
    act(() => other.current.toggleKind("diff", "right"));
    act(() => sweepOrphanPaneLayouts(new Set(["s1"])));
    expect(savedSessions()).toEqual(["s1"]);
    act(() => sweepOrphanPaneLayouts(new Set()));
    expect(docks(result.current.layout)).toEqual([["diff", "terminal:s1:0"], []]);
  });
});

describe("usePaneLayout upgrade from v2", () => {
  const V2_KEY = "aoe-pane-layout-v2";
  const shells = (l: DockLayout) => [dockTabs(l, "right"), dockTabs(l, "bottom"), l.nextTerminalIndex];

  it("keeps and binds the terminals of a v2 Session so a new tab never reuses a live shell, then writes v4", () => {
    // v2 stored unbound `terminal:<n>` ids.
    const v2 = (right: string[], bottom: string[], next: number) => ({
      ...layout(right, bottom),
      nextTerminalIndex: next,
    });
    localStorage.setItem(
      V2_KEY,
      JSON.stringify({
        version: 2,
        template: emptyLayout(),
        sessions: { s1: v2(["diff", "terminal:0", "terminal:1"], ["terminal:2"], 3), s2: layout(["diff"]) },
      }),
    );
    const { result } = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS));
    expect(shells(result.current.layout)).toEqual([["diff", "terminal:s1:0", "terminal:s1:1"], ["terminal:s1:2"], 3]);

    act(() => sweepOrphanPaneLayouts(new Set(["s1", "s2"])));
    expect(savedSessions()).toEqual(["s1"]);
    expect(localStorage.getItem(V2_KEY)).toBeNull();
    act(() => result.current.addTerminal("right"));
    expect(dockTabs(result.current.layout, "right")).toContain("terminal:s1:3");
  });
});

describe("usePaneLayout upgrade from v3", () => {
  it("binds each Session's terminals to its own shells and keeps them per Session until a change", () => {
    persistV3({
      s1: { right: [{ tabs: ["terminal:0", "terminal:1"], active: "terminal:1" }], bottom: [], nextTerminalIndex: 2 },
      s2: { right: [{ tabs: ["diff", "terminal:0"], active: "terminal:0" }], bottom: [], nextTerminalIndex: 1 },
    });
    const s1 = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS)).result;
    const s2 = renderHook(() => usePaneLayout("s2", false, CLOSED, NO_PLUGINS)).result;
    expect(groups(s1.current.layout)).toEqual([[["terminal:s1:0", "terminal:s1:1"], "terminal:s1:1"]]);
    expect(groups(s2.current.layout)).toEqual([[["diff", "terminal:s2:0"], "terminal:s2:0"]]);

    // The first change shares every saved Session's terminals, so it closes none of another Session's.
    act(() => s1.current.setDockCollapsed("bottom", true));
    expect(saved().terminals).toEqual([
      { id: "terminal:s1:0", dock: "right" },
      { id: "terminal:s1:1", dock: "right" },
      { id: "terminal:s2:0", dock: "right" },
    ]);
    expect(groups(s2.current.layout)).toEqual([
      [["diff", "terminal:s1:0", "terminal:s1:1", "terminal:s2:0"], "terminal:s2:0"],
    ]);
    act(() => sweepOrphanPaneLayouts(new Set(["s1", "s2"])));
    expect(localStorage.getItem(V3_KEY)).toBeNull();
  });
});

describe("terminal tabs across Sessions", () => {
  const hook = (session: string, prefs = CLOSED) =>
    renderHook(() => usePaneLayout(session, false, prefs, NO_PLUGINS)).result;

  it("keeps another Session's tab when its own terminals toggle, and closes tabs of a gone Session", () => {
    const s1 = hook("s1");
    act(() => s1.current.toggleKind("terminal", "right"));
    const s2 = hook("s2");
    act(() => s2.current.toggleKind("terminal", "bottom"));
    expect([dockTabs(s1.current.layout, "right"), dockTabs(s1.current.layout, "bottom")]).toEqual([
      ["terminal:s1:0"],
      ["terminal:s2:0"],
    ]);
    act(() => s2.current.toggleKind("terminal", "bottom"));
    expect(terminalPlacements(s1.current.layout)).toEqual([{ id: "terminal:s1:0", dock: "right" }]);

    act(() => s2.current.openTab("terminal:s2:3", "right"));
    act(() => sweepOrphanPaneLayouts(new Set(["s1"])));
    expect(dockTabs(s1.current.layout, "right")).toEqual(["terminal:s1:0"]);
    expect(saved().terminals).toEqual([{ id: "terminal:s1:0", dock: "right" }]);
  });
});

describe("page terminal panel", () => {
  it("keeps the home terminal out of the Sessions' docks and shares the Sessions' tabs both ways", () => {
    const session = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS)).result;
    const page = renderHook(() => usePagePanel()).result;
    const inSession = () => dockTabs(session.current.layout, "right");
    act(() => session.current.openTab("terminal:s1:0", "right"));
    act(() => page.current.show("terminal:home:0"));
    expect(page.current.panel).toEqual({
      open: true,
      tabs: ["terminal:s1:0", "terminal:home:0"],
      active: "terminal:home:0",
    });
    expect(inSession()).toEqual(["terminal:s1:0"]);

    act(() => page.current.show("terminal:s2:0"));
    expect(inSession()).toEqual(["terminal:s1:0", "terminal:s2:0"]);
    act(() => page.current.closeTab("terminal:s1:0", () => true));
    act(() => session.current.closeTab("terminal:s2:0"));
    expect(inSession()).toEqual([]);

    // A swept store keeps the home tab, whose owner is no Session.
    act(() => sweepOrphanPaneLayouts(new Set(["home"])));
    expect(page.current.panel).toEqual({ open: true, tabs: ["terminal:home:0"], active: "terminal:home:0" });
    act(() => page.current.closeTab("terminal:home:0", () => true));
    expect(page.current.panel).toEqual({ open: false, tabs: [], active: null });
  });

  const visible = (id: string) => !id.includes("trashed");

  it("shows the visible tab in the closed one's place, and closes after the last visible one", () => {
    const page = renderHook(() => usePagePanel()).result;
    for (const id of ["home:0", "home:1", "trashed:0", "home:2"]) act(() => page.current.show(`terminal:${id}`));
    act(() => page.current.show("terminal:home:1"));
    act(() => page.current.closeTab("terminal:home:1", visible));
    expect(page.current.panel.active).toBe("terminal:home:2");
    act(() => page.current.closeTab("terminal:home:2", visible));
    expect(page.current.panel).toMatchObject({ open: true, active: "terminal:home:0" });
    act(() => page.current.closeTab("terminal:home:0", visible));
    expect(page.current.panel).toEqual({ open: false, tabs: ["terminal:trashed:0"], active: null });
  });

  it("shows the visible tab in the place of one closed in a Session's dock", () => {
    const session = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS, visible)).result;
    const page = renderHook(() => usePagePanel()).result;
    for (const id of ["s1:1", "trashed:0", "home:0", "s1:1"]) act(() => page.current.show(`terminal:${id}`));
    act(() => session.current.closeTab("terminal:s1:1"));
    expect(page.current.panel.active).toBe("terminal:home:0");
  });

  it("closes with its last visible tab closed in a Session's dock, and stays closed", () => {
    const session = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS, visible)).result;
    const page = renderHook(() => usePagePanel()).result;
    act(() => page.current.show("terminal:trashed:0"));
    act(() => page.current.show("terminal:s1:1"));
    // The stored panel does not hold this one yet, but shows it.
    act(() => session.current.addTerminal("bottom", 2));
    act(() => session.current.closeTab("terminal:s1:1"));
    expect(page.current.panel.open).toBe(true);
    act(() => session.current.closeTab("terminal:s1:2"));
    act(() => session.current.addTerminal("bottom", 3));
    expect(page.current.panel).toMatchObject({ open: false, tabs: ["terminal:trashed:0", "terminal:s1:3"] });
  });

  it.each([1, 2])("hides only the layout it checked when another browser tab writes before look %i at it", (look) => {
    const page = renderHook(() => usePagePanel()).result;
    act(() => page.current.show("terminal:s1:0"));
    const newer = JSON.stringify({ ...saved(), page: { open: true, tabs: ["terminal:home:0"], active: null } });
    const read = Storage.prototype.getItem;
    let looks = 0;
    const spy = vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, key) {
      if (++looks === look) localStorage.setItem(V4_KEY, newer);
      return read.call(this, key);
    });
    act(() => void page.current.hideIfUnchanged());
    spy.mockRestore();
    expect(looks).toBeGreaterThanOrEqual(look);
    expect(localStorage.getItem(V4_KEY)).toBe(newer);
  });

  it("closes a Session's tab there too when the layouts were saved before tabs were shared", () => {
    const sessions = { s1: layout(["terminal:s1:0", "terminal:s1:1"]), s2: layout(["terminal:s2:0"]) };
    localStorage.setItem(V3_KEY, JSON.stringify({ version: 3, sessions }));
    const session = renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS)).result;
    const page = renderHook(() => usePagePanel()).result;
    act(() => page.current.show("terminal:s1:1"));
    act(() => page.current.closeTab("terminal:s1:1", () => true));
    expect(dockTabs(session.current.layout, "right")).toEqual(["terminal:s1:0", "terminal:s2:0"]);
  });
});

describe("usePaneLayout file edit guard", () => {
  const key = fileDraftKey("s1", "notes.txt");
  const original = { content: "", version: "v1", is_binary: false, truncated: false };
  afterEach(() => {
    setFileDraft(key, null);
    vi.restoreAllMocks();
  });

  /** A dirty Files editor in the right dock beside a terminal in the bottom dock. */
  function editing(start = layout(["files"], ["terminal:s1:0"]), tabAvailable?: (id: string) => boolean) {
    persistV3({ s1: start });
    const discard = vi.fn();
    setFileDraft(key, { original, text: "draft", pendingSave: null });
    const release = registerFileEditor(key, "files", discard);
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    return {
      result: renderHook(() => usePaneLayout("s1", false, CLOSED, NO_PLUGINS, tabAvailable)).result,
      discard,
      release,
      confirm,
    };
  }

  it("asks before hiding or moving the edited tab and keeps the layout when declined", () => {
    const { result, discard, release, confirm } = editing();
    act(() => result.current.openTab("diff", "right"));
    act(() => result.current.moveTab("files", "bottom"));
    act(() => result.current.setDockCollapsed("right", true));
    expect([dockTabs(result.current.layout, "right"), isDockCollapsed(result.current.layout, "right")]).toEqual([
      ["files"],
      false,
    ]);
    expect([confirm.mock.calls.length, discard.mock.calls.length]).toEqual([3, 0]);
    confirm.mockReturnValue(true);
    act(() => result.current.closeTab("files"));
    expect(dockTabs(result.current.layout, "right")).toEqual([]);
    expect(discard).toHaveBeenCalledOnce();
    release();
  });

  it("asks before a close's side effect and skips it when declined or a save is pending", async () => {
    const start = placeTab(layout(["terminal:s1:1", "files"]), "files", { dock: "right", group: 1, newGroup: true });
    const { result, release, confirm } = editing(start);
    const kill = vi.fn(async () => true);
    act(() => result.current.closeTab("terminal:s1:1", kill));
    expect([confirm.mock.calls.length, kill.mock.calls.length]).toEqual([1, 0]);
    setFileDraft(key, { original, text: "draft", pendingSave: { promise: new Promise(() => {}) } });
    act(() => result.current.closeTab("terminal:s1:1", kill));
    expect([confirm.mock.calls.length, kill.mock.calls.length]).toEqual([1, 0]);
    setFileDraft(key, { original, text: "draft", pendingSave: null });
    confirm.mockReturnValue(true);
    await act(async () => result.current.closeTab("terminal:s1:1", kill));
    expect(kill).toHaveBeenCalledOnce();
    expect(dockTabs(result.current.layout, "right")).toEqual(["files"]);
    release();
  });

  it("keeps the tab when its close side effect fails", async () => {
    const { result, release, confirm } = editing(layout(["files"], ["terminal:s1:1"]));
    await act(async () => result.current.closeTab("terminal:s1:1", async () => false));
    expect(dockTabs(result.current.layout, "bottom")).toEqual(["terminal:s1:1"]);
    expect(confirm).not.toHaveBeenCalled();
    release();
  });
});
