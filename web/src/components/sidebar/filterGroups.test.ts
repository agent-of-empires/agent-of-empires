import { describe, expect, it } from "vitest";
import { type SidebarGroup, type SidebarWorkspaceView } from "../../lib/sidebarGroups";
import type { Workspace } from "../../lib/types";
import {
  filterFlat,
  makeRowFilter,
  menuTests,
  renderedOrder,
  shownSessionCount,
  sunkViews,
  type MenuSelection,
} from "./filterGroups";

type SessionStub = {
  id: string;
  status?: string;
  tool?: string;
  archived_at?: string;
};

const workspace = (id: string, sessions: SessionStub[]): Workspace => ({ id, sessions }) as unknown as Workspace;

const group = (id: string, views: SidebarWorkspaceView[]): SidebarGroup => ({ id, workspaces: views }) as SidebarGroup;

const archived = (status: string, workspaceId: string, sessionId: string): SidebarWorkspaceView => ({
  key: `${status}::${workspaceId}`,
  workspace: workspace(workspaceId, [{ id: sessionId, archived_at: "2026-01-01T00:00:00Z" }]),
});

describe("sunkViews", () => {
  it("lists a workspace sliced across Groups once, with every archived session", () => {
    const groups = [
      group("status:Idle", [archived("Idle", "w1", "s-idle")]),
      group("status:Running", [archived("Running", "w1", "s-running")]),
      group("status:Stopped", [archived("Stopped", "w2", "s-stopped")]),
    ];
    const views = sunkViews(groups);
    expect(views.map((v) => v.workspace.id)).toEqual(["w1", "w2"]);
    expect(views[0]!.workspace.sessions.map((s) => s.id)).toEqual(["s-idle", "s-running"]);
  });
});

const live = (id: string): SidebarWorkspaceView => ({
  key: `${id}-row`,
  workspace: workspace(id, [{ id: `${id}-s` }]),
});

const sunkSlice = (status: string, id: string, sessionId: string): SidebarWorkspaceView => ({
  key: `${status}::${id}`,
  workspace: workspace(id, [{ id: sessionId, archived_at: "2026-01-01T00:00:00Z" }]),
});

describe("renderedOrder", () => {
  it("orders live row keys and skips rows under a collapsed group", () => {
    const open = group("open", [live("a")]);
    const shut = { ...group("shut", [live("b")]), collapsed: true };
    expect(renderedOrder([open, shut], false, false)).toEqual(["a-row"]);
    // A filter expands every group, matching what the list renders.
    expect(renderedOrder([open, shut], true, false)).toEqual(["a-row", "b-row"]);
  });

  it("keys the footer once per workspace, from the rows it renders", () => {
    const groups = [
      group("status:Waiting", [sunkSlice("Waiting", "w1", "s-wait")]),
      group("status:Running", [sunkSlice("Running", "w1", "s-run")]),
      group("status:Stopped", [sunkSlice("Stopped", "w2", "s-stop")]),
    ];
    // w1 has two archived slices but one footer row; a range must not reach the hidden slice.
    expect(renderedOrder([], false, true, groups)).toEqual(["Waiting::w1", "Stopped::w2"]);
    expect(renderedOrder([], false, false, groups)).toEqual([]);
  });
});

describe("the filter bar's counts and sentence", () => {
  it("counts the Sessions an expanded row lists: a row of two with an archived sibling, a workspace sliced into two Groups, and no footer row", () => {
    const row = (key: string, id: string, sessions: SessionStub[]): SidebarWorkspaceView => ({
      key,
      workspace: workspace(id, sessions),
    });
    const groups = [
      // w1's Group "a" slice holds two live Sessions and an archived sibling, which its expanded row lists; its
      // Group "b" slice holds a fourth. w2 is archived only, so it sits in the footer.
      group("a", [
        row("a::w1", "w1", [{ id: "s1", status: "Waiting" }, { id: "s2" }, { id: "s3", archived_at: "2026-01-01" }]),
        archived("a", "w2", "s-w2"),
      ]),
      group("b", [row("b::w1", "w1", [{ id: "s4", status: "Waiting" }])]),
    ];
    expect(shownSessionCount(groups)).toBe(4);
    expect(shownSessionCount(groups, (s) => s.status === "Waiting")).toBe(2);
    expect(shownSessionCount([])).toBe(0);
  });
});

describe("the Filter menu", () => {
  const pick = (p: Partial<Record<keyof MenuSelection, string[]>>): MenuSelection => ({
    status: new Set(p.status),
    agent: new Set(p.agent),
    project: new Set(p.project),
  });
  const view = (id: string, projectPath: string, sessions: SessionStub[]): SidebarWorkspaceView => ({
    key: id,
    workspace: { ...workspace(id, sessions), projectPath } as Workspace,
  });
  // `mixed` has a Running claude Session and an Idle codex one.
  const groups = [
    group("g", [
      view("mixed", "/r/aoe", [
        { id: "m1", status: "Running", tool: "claude" },
        { id: "m2", status: "Idle", tool: "codex" },
      ]),
      view("idle", "/r/thyme", [{ id: "i1", status: "Idle", tool: "claude" }]),
    ]),
  ];
  const shown = (sel: MenuSelection, extra: ((s: Workspace["sessions"][number]) => boolean)[] = []) => {
    const t = menuTests(sel);
    const keep = makeRowFilter("", t.path, [...(t.session ? [t.session] : []), ...extra]);
    return filterFlat(groups, keep).flatMap((g) => g.workspaces.map((v) => v.key));
  };

  it("keeps a row only when one of its Sessions passes every section, so two Sessions can't each meet one", () => {
    expect(shown(pick({ status: ["Running"] }))).toEqual(["mixed"]);
    expect(shown(pick({ status: ["Running"], agent: ["claude"] }))).toEqual(["mixed"]);
    expect(shown(pick({ status: ["Running"], agent: ["codex"] }))).toEqual([]);
    // A change from #6478: a facet and Needs you met by different Sessions of one row no longer keep it.
    const onM1 = (s: Workspace["sessions"][number]) => s.id === "m1";
    const onM2 = (s: Workspace["sessions"][number]) => s.id === "m2";
    expect(shown(pick({}), [onM1, onM2])).toEqual([]);
    expect(shown(pick({}), [onM1])).toEqual(["mixed"]);
  });
});
