import { describe, expect, it } from "vitest";
import { type SidebarGroup, type SidebarWorkspaceView } from "../../lib/sidebarGroups";
import type { SessionResponse } from "../../lib/types";
import { makeSession, makeWorkspace } from "../__tests__/fixtures";
import {
  filterFlat,
  makeRowFilter,
  menuOptionCounts,
  menuTests,
  renderedOrder,
  sunkViews,
  type MenuSelection,
} from "./filterGroups";

type SessionStub = Pick<SessionResponse, "id"> & Partial<SessionResponse>;

const workspace = (id: string, sessions: SessionStub[]) => makeWorkspace(id, sessions.map(makeSession));

const group = (id: string, views: SidebarWorkspaceView[]): SidebarGroup => ({
  id,
  kind: "sessionGroup",
  displayName: id,
  remoteOwnerKey: null,
  workspaces: views,
  status: "idle",
  collapsed: false,
  capabilities: { create: "generic" },
  registeredProjects: [],
  pinned: false,
  pinnedEmpty: false,
});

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

  it("keys the Hidden section after the list: hidden Groups' rows unless folded, then rows hidden alone", () => {
    const view = (id: string, sessions: SessionStub[]) => ({ key: `${id}-row`, workspace: workspace(id, sessions) });
    const groups = [
      group("g", [
        view("alone", [{ id: "a", hidden: true }]),
        live("shown"),
        // A live sibling keeps the row in the list.
        view("mixed", [{ id: "m1", hidden: true }, { id: "m2" }]),
        view("byGroup", [{ id: "b", hidden: true, hidden_group: "old" }]),
      ]),
    ];
    expect(renderedOrder(groups, false, false)).toEqual(["shown-row", "mixed-row"]);
    expect(renderedOrder(groups, false, false, groups, { expanded: true })).toEqual([
      "shown-row",
      "mixed-row",
      "byGroup-row",
      "alone-row",
    ]);
    const folded = new Set(["old"]);
    expect(renderedOrder(groups, false, false, groups, { expanded: true, folded })).toEqual([
      "shown-row",
      "mixed-row",
      "alone-row",
    ]);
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
    workspace: { ...workspace(id, sessions), projectPath },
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
  const shown = (sel: MenuSelection, extra: ((s: SessionResponse) => boolean)[] = []) => {
    const t = menuTests(sel, true);
    const keep = makeRowFilter("", t.path, [...(t.session ? [t.session] : []), ...extra]);
    return filterFlat(groups, keep).flatMap((g) => g.workspaces.map((v) => v.key));
  };

  it("keeps a row only when one of its Sessions passes every section, so two Sessions can't each meet one", () => {
    expect(shown(pick({ status: ["Running"] }))).toEqual(["mixed"]);
    expect(shown(pick({ status: ["Running"], agent: ["claude"] }))).toEqual(["mixed"]);
    expect(shown(pick({ status: ["Running"], agent: ["codex"] }))).toEqual([]);
    // A change from #6478: a facet and Needs you met by different Sessions of one row no longer keep it.
    const onM1 = (s: SessionResponse) => s.id === "m1";
    const onM2 = (s: SessionResponse) => s.id === "m2";
    expect(shown(pick({}), [onM1, onM2])).toEqual([]);
    expect(shown(pick({}), [onM1])).toEqual(["mixed"]);
  });

  it("counts a Session with the unread dot under Unread and not under Idle, while the indicator is on", () => {
    const rows = [
      group("g", [
        view("w", "/r/aoe", [
          { id: "dot", status: "Idle", unread: true },
          { id: "seen", status: "Idle" },
          // A live status outranks the dot.
          { id: "working", status: "Running", unread: true },
        ]),
      ]),
    ];
    const passing = (status: string, unreadOn: boolean) => {
      const keep = menuTests(pick({ status: [status] }), unreadOn).session!;
      return rows[0]!.workspaces[0]!.workspace.sessions.filter(keep).map((s) => s.id);
    };
    expect([...menuOptionCounts(rows, true).status]).toEqual([
      ["Unread", 1],
      ["Idle", 1],
      ["Running", 1],
    ]);
    expect(passing("Unread", true)).toEqual(["dot"]);
    expect(passing("Idle", true)).toEqual(["seen"]);
    expect(passing("Idle", false)).toEqual(["dot", "seen"]);
    expect(menuTests(pick({ status: ["Unread"] }), false).session).toBeNull();
  });
});
