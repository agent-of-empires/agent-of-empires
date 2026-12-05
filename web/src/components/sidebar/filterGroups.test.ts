import { describe, expect, it } from "vitest";
import { type NestedSidebarGroup, type SidebarGroup, type SidebarWorkspaceView } from "../../lib/sidebarGroups";
import type { Workspace } from "../../lib/types";
import {
  filterFlat,
  makeRowFilter,
  menuOptionCounts,
  menuTests,
  noMatchSentence,
  renderedOrder,
  shownSessionCount,
  sunkViews,
  visibleSubgroups,
  type MenuSelection,
} from "./filterGroups";

type SessionStub = {
  id: string;
  status?: string;
  tool?: string;
  archived_at?: string;
  snoozed_until?: string;
  last_accessed_at?: string;
  trashed_at?: string;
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

  it("leaves live and trashed workspaces to the main list and the trash menu", () => {
    const groups = [
      group("status:Idle", [
        { key: "Idle::live", workspace: workspace("live", [{ id: "s-live" }]) },
        {
          key: "Idle::trashed",
          workspace: workspace("trashed", [{ id: "s-trashed", trashed_at: "2026-01-01T00:00:00Z" }]),
        },
      ]),
    ];
    expect(sunkViews(groups)).toEqual([]);
  });

  it("lists archived rows newest first, then snoozed rows soonest wake first, whatever the group order", () => {
    const row = (groupId: string, id: string, sessions: SessionStub[]) => ({
      key: `${groupId}::${id}`,
      workspace: workspace(id, sessions),
    });
    const groups = [
      group("a", [
        row("a", "late-wake", [{ id: "s1", snoozed_until: "2027-06-01T00:00:00Z" }]),
        row("a", "old", [{ id: "s2", archived_at: "2026-01-01T00:00:00Z", last_accessed_at: "2026-06-01T00:00:00Z" }]),
        row("a", "stale", [{ id: "s3", archived_at: "2026-01-01T00:00:00Z" }]),
      ]),
      group("b", [
        row("b", "soon-wake", [{ id: "s4", snoozed_until: "2027-01-01T00:00:00Z" }]),
        row("b", "mixed", [
          { id: "s5", archived_at: "2026-01-01T00:00:00Z" },
          { id: "s6", archived_at: "2026-04-01T00:00:00Z" },
        ]),
        row("b", "trashed-and-snoozed", [
          { id: "s7", trashed_at: "2026-02-01T00:00:00Z" },
          { id: "s8", snoozed_until: "2027-03-01T00:00:00Z" },
        ]),
      ]),
    ];
    // A future wake time never outranks an archive; archived_at wins over later activity; ties keep group order.
    expect(sunkViews(groups).map((v) => v.workspace.id)).toEqual([
      "mixed",
      "old",
      "stale",
      "soon-wake",
      "trashed-and-snoozed",
      "late-wake",
    ]);
    expect(renderedOrder([], false, true, groups)).toEqual([
      "b::mixed",
      "a::old",
      "a::stale",
      "b::soon-wake",
      "b::trashed-and-snoozed",
      "a::late-wake",
    ]);
  });

  it.each<{ name: string; a: SessionStub[]; b: SessionStub[] }>([
    {
      name: "a trashed sibling with later activity",
      a: [
        { id: "s1", archived_at: "2026-01-01T00:00:00Z" },
        { id: "s2", trashed_at: "2026-05-01T00:00:00Z", last_accessed_at: "2026-05-01T00:00:00Z" },
      ],
      b: [{ id: "s3", archived_at: "2026-03-01T00:00:00Z" }],
    },
    {
      name: "a trashed sibling with a later archived_at",
      a: [
        { id: "s1", archived_at: "2026-01-01T00:00:00Z" },
        { id: "s2", archived_at: "2026-05-01T00:00:00Z", trashed_at: "2026-05-02T00:00:00Z" },
      ],
      b: [{ id: "s3", archived_at: "2026-03-01T00:00:00Z" }],
    },
    {
      name: "a trashed archived sibling on a snoozed workspace",
      a: [
        { id: "s1", snoozed_until: "2027-06-01T00:00:00Z" },
        { id: "s2", archived_at: "2026-01-01T00:00:00Z", trashed_at: "2026-05-01T00:00:00Z" },
      ],
      b: [{ id: "s3", archived_at: "2025-12-01T00:00:00Z" }],
    },
    {
      name: "a trashed sibling with an earlier snoozed_until",
      a: [
        { id: "s1", snoozed_until: "2027-06-01T00:00:00Z" },
        { id: "s2", snoozed_until: "2027-01-01T00:00:00Z", trashed_at: "2026-05-01T00:00:00Z" },
      ],
      b: [{ id: "s3", snoozed_until: "2027-03-01T00:00:00Z" }],
    },
  ])("ignores $name when ordering the footer", ({ a, b }) => {
    const groups = [
      group("a", [
        { key: "a::ws-a", workspace: workspace("ws-a", a) },
        { key: "a::ws-b", workspace: workspace("ws-b", b) },
      ]),
    ];
    expect(sunkViews(groups).map((v) => v.workspace.id)).toEqual(["ws-b", "ws-a"]);
    expect(renderedOrder([], false, true, groups)).toEqual(["a::ws-b", "a::ws-a"]);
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

describe("visible parents", () => {
  it("drops the children a collapsed repo hides", () => {
    const nested = [
      { repo: group("/a", []), subgroups: [group("feature", [live("a")])] },
      { repo: { ...group("/b", []), collapsed: true }, subgroups: [group("fix", [live("b")])] },
    ] as NestedSidebarGroup[];
    expect(visibleSubgroups(nested, false).map((g) => g.id)).toEqual(["feature"]);
    expect(visibleSubgroups(nested, true).map((g) => g.id)).toEqual(["feature", "fix"]);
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

  it.each<[string, boolean, boolean, string]>([
    ["deploy", false, false, "Nothing matches \u201cdeploy\u201d."],
    ["", true, false, "Nothing is waiting for you."],
    ["deploy", true, false, "Nothing waiting for you matches \u201cdeploy\u201d."],
    ["", false, true, "Nothing passes the filters."],
    ["deploy", true, true, "Nothing waiting for you matches \u201cdeploy\u201d and passes the filters."],
  ])("names what is on: %j, Needs you %j, menu filters %j", (query, needsYou, menu, sentence) => {
    expect(noMatchSentence(query, needsYou, menu)).toBe(sentence);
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

  it("combines options within a section with OR, and Project by the row's path", () => {
    expect(shown(pick({ status: ["Running", "Idle"] }))).toEqual(["mixed", "idle"]);
    expect(shown(pick({ agent: ["codex", "claude"] }))).toEqual(["mixed", "idle"]);
    expect(shown(pick({ project: ["/r/thyme"] }))).toEqual(["idle"]);
    expect(shown(pick({ project: ["/r/thyme"], status: ["Running"] }))).toEqual([]);
    expect(shown(pick({}))).toEqual(["mixed", "idle"]);
  });

  it("counts the Sessions an expanded row lists per option, each once, across Groups slices", () => {
    const counts = menuOptionCounts([
      ...groups,
      group("h", [
        view("mixed", "/r/aoe", [
          { id: "m3", status: "Running", tool: "claude" },
          { id: "m4", status: "Waiting", tool: "claude", archived_at: "2026-01-01" },
        ]),
      ]),
    ]);
    // m4, archived beside the live m3, is listed by its expanded row, so it counts as the line counts it.
    expect(Object.fromEntries(counts.status)).toEqual({ Running: 2, Idle: 2, Waiting: 1 });
    expect(Object.fromEntries(counts.agent)).toEqual({ claude: 4, codex: 1 });
    expect(Object.fromEntries(counts.project)).toEqual({ "/r/aoe": 4, "/r/thyme": 1 });
  });

  it("lists, counts and keeps an archived sibling's Status as the line counts it, and leaves the footer out", () => {
    const pickable = [
      group("g", [
        view("busy", "/r/aoe", [
          { id: "b1", status: "Running" },
          { id: "b2", status: "Idle", archived_at: "2026-01-01" },
        ]),
        view("gone", "/r/old", [{ id: "g1", status: "Idle", archived_at: "2026-01-01" }]),
      ]),
    ];
    // Idle is listed for busy's archived b2 only; the archived-only row sits in the footer and adds nothing.
    expect(menuOptionCounts(pickable).status.get("Idle")).toBe(1);
    const t = menuTests(pick({ status: ["Idle"] }));
    const keep = makeRowFilter("", t.path, [t.session!]);
    const shownRows = filterFlat(pickable, keep);
    // busy shows for its archived b2; gone is sunk, so neither the line nor the menu counts it.
    expect(shownRows.flatMap((g) => g.workspaces.map((v) => v.key))).toContain("busy");
    expect(shownSessionCount(shownRows, t.session!)).toBe(1);
  });
});
