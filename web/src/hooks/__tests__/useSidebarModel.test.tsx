// @vitest-environment jsdom

import { createElement, useLayoutEffect } from "react";
import { act, render, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginUiEntry, SidebarView, WorkspaceOrderingPatch } from "../../lib/api";
import { reportFeatureUse } from "../../lib/featureUse";
import { PluginUiProvider } from "../../lib/pluginUiContext";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import type { SessionResponse } from "../../lib/types";
import { useSidebarModel, type PluginSortRef } from "../app/useSidebarModel";
import { useSessions } from "../useSessions";
import { useWorkspaces } from "../useWorkspaces";
import { session } from "./fixtures";

let pluginEntries: PluginUiEntry[] = [];
const pluginPages: never[] = [];
vi.mock("../usePluginUiState", () => ({
  usePluginUiState: () => ({
    entries: structuredClone(pluginEntries),
    revisions: {},
    generation: 0,
    pages: pluginPages,
    isRefreshing: false,
    poke: () => {},
  }),
}));

/** What the Daemon serves; each write bumps the revision like a published snapshot. */
interface Daemon {
  revision: number;
  sessions: SessionResponse[];
  workspace_ordering: string[];
  repository_order: string[];
  sidebar_view: SidebarView;
  group_order: Record<string, string[]>;
}

const row = (id: string, repo: string, title: string, created_at = "2025-01-01T00:00:00Z") =>
  session({ id, title, project_path: repo, branch: id, group_path: "", created_at });
const wsId = (s: SessionResponse) => `${s.project_path}::${s.branch}`;
const same = (a: string[], b: string[]) => a.length === b.length && a.every((x, i) => x === b[i]);
const parentOf = (p: string) => p.slice(0, Math.max(0, p.lastIndexOf("/")));
/** Whether the paths `stored` and `base` both name stand among their siblings in the same order, as the Daemon checks. */
const sameSiblings = (stored: string[], base: string[]) => {
  const kept = stored.filter((p) => base.includes(p));
  const expected = base.filter((p) => kept.includes(p));
  const under = (list: string[], parent: string) => list.filter((p) => parentOf(p) === parent);
  return expected.every((p) => same(under(kept, parentOf(p)), under(expected, parentOf(p))));
};

let daemon: Daemon;
const writes: { method: string; body: unknown }[] = [];
/** The `client` of each view patch, which every web write names. */
const patchClients: unknown[] = [];

/** Records a view patch without its `client` and applies it as the Daemon does. */
function patchView(body: Record<string, unknown>) {
  const { client, ...patch } = body;
  patchClients.push(client);
  writes.push({ method: "PATCH", body: patch });
  const { base_sort: _, ...change } = patch;
  const view: SidebarView = { ...daemon.sidebar_view, ...(change as Partial<SidebarView>) };
  if (patch.sort || patch.group_by) view.changed_by = client as SidebarView["changed_by"];
  if (patch.sort || patch.web_plugin_sort === null) delete view.web_plugin_sort;
  return view;
}
const runtime = (revision: number) => ({ "aoe-runtime-epoch": "boot", "aoe-runtime-revision": String(revision) });
const servedSessions = () =>
  HttpResponse.json(
    {
      sessions: daemon.sessions,
      workspace_ordering: daemon.workspace_ordering,
      repository_order: daemon.repository_order,
      sidebar_view: daemon.sidebar_view,
      group_order: daemon.group_order,
    },
    { headers: runtime(daemon.revision) },
  );
const server = setupServer(
  http.get("*/api/sessions", () => servedSessions()),
  http.patch("*/api/sidebar-view", async ({ request }) => {
    const body = (await request.json()) as Record<string, unknown>;
    const view = patchView(body);
    if (body.base_sort && body.base_sort !== daemon.sidebar_view.sort) return HttpResponse.json({}, { status: 409 });
    daemon.sidebar_view = view;
    daemon.revision += 1;
    return HttpResponse.json(daemon.sidebar_view, { headers: runtime(daemon.revision) });
  }),
  http.put("*/api/workspace-ordering", async ({ request }) => {
    const body = (await request.json()) as WorkspaceOrderingPatch;
    writes.push({ method: "PUT", body });
    const { base, base_sort, base_groups } = body;
    if (
      (base && !(same(base.order, daemon.workspace_ordering) && same(base.repositories, daemon.repository_order))) ||
      (base_sort && base_sort !== daemon.sidebar_view.sort) ||
      Object.entries(base_groups ?? {}).some(([p, paths]) => !sameSiblings(daemon.group_order[p] ?? [], paths))
    ) {
      return HttpResponse.json({ message: "stale" }, { status: 409 });
    }
    if (body.order) daemon.workspace_ordering = body.order;
    if (body.repositories) daemon.repository_order = body.repositories;
    daemon.revision += 1;
    return HttpResponse.json({ order: daemon.workspace_ordering }, { headers: runtime(daemon.revision) });
  }),
  http.post("*/api/reorder", async ({ request }) => {
    const body = (await request.json()) as ReorderBody;
    writes.push({ method: "POST", body });
    if (
      (body.base && !sameSiblings(daemon.group_order[body.group.profile] ?? [], body.base)) ||
      (body.base_sort && body.base_sort !== daemon.sidebar_view.sort)
    ) {
      return HttpResponse.json({ status: "stale" });
    }
    if (!reorder(body)) return HttpResponse.json({ status: "at_edge" });
    daemon.revision += 1;
    return HttpResponse.json({ status: "moved", destination: null }, { headers: runtime(daemon.revision) });
  }),
);

interface ReorderBody {
  group: { profile: string; path: string };
  direction: "up" | "down";
  siblings?: string[];
  base?: string[];
  base_sort?: string;
}

/** Arranges the listed siblings slot for slot, then swaps the Group with its neighbour, as the Daemon does. */
function reorder(body: ReorderBody): boolean {
  const order = (daemon.group_order[body.group.profile] ??= []);
  // A Group that only sessions name joins the tree at the end.
  order.push(...(body.siblings ?? []).filter((p) => !order.includes(p)));
  const siblings = order.flatMap((p, i) => (parentOf(p) === parentOf(body.group.path) ? [i] : []));
  const wanted = (body.siblings ?? []).filter((p) => siblings.some((i) => order[i] === p));
  const slots = siblings.filter((i) => wanted.includes(order[i]!));
  slots.forEach((slot, n) => (order[slot] = wanted[n]!));
  const at = siblings.findIndex((i) => order[i] === body.group.path);
  const to = siblings[at + (body.direction === "up" ? -1 : 1)];
  if (at < 0 || to === undefined) return false;
  [order[siblings[at]!], order[to]] = [order[to]!, order[siblings[at]!]!];
  return true;
}
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  expect(patchClients.every((c) => c === "web")).toBe(true);
  patchClients.length = 0;
  server.resetHandlers();
  vi.restoreAllMocks();
  toastBus.handler = null;
});
afterAll(() => server.close());

/** The toasts a hook raised; `undo` runs the newest Undo offer as its button would. */
const toasts = {
  info: vi.fn(),
  undo: [] as { message: string; run: () => boolean | void; dismissed: boolean }[],
};
const toastApi = {
  info: toasts.info,
  infoAction: (message: string, _label: string, run: () => boolean | void) => {
    const offer = { message, run, dismissed: false };
    toasts.undo.push(offer);
    return () => void (offer.dismissed = true);
  },
} as unknown as ToastApi;

/** A handler that answers its requests only once released, in the order they arrived. */
function heldWrites(method: "patch" | "put", path: string) {
  const releases: (() => void)[] = [];
  server.use(
    http[method](path, async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      const view = method === "patch" ? patchView(body) : null;
      if (!view) writes.push({ method: method.toUpperCase(), body });
      await new Promise<void>((r) => releases.push(r));
      if (view) daemon.sidebar_view = view;
      else {
        if (body.order) daemon.workspace_ordering = body.order as string[];
        if (body.repositories) daemon.repository_order = body.repositories as string[];
      }
      daemon.revision += 1;
      return HttpResponse.json({}, { headers: runtime(daemon.revision) });
    }),
  );
  return releases;
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  toasts.info.mockClear();
  toasts.undo.length = 0;
  toastBus.handler = toastApi;
  writes.length = 0;
  pluginEntries = [];
  vi.mocked(reportFeatureUse).mockClear();
  const sessions = [
    row("b2", "/r/beta", "zulu", "2025-01-02T00:00:00Z"),
    row("b1", "/r/beta", "alpha"),
    row("a1", "/r/Alpha", "mike"),
  ];
  daemon = {
    revision: 1,
    sessions,
    workspace_ordering: sessions.map(wsId),
    repository_order: ["/r/beta", "/r/Alpha"],
    sidebar_view: { group_by: "project", sort: "custom" },
    group_order: {},
  };
});

function mount({ viewWritable = true } = {}) {
  return renderHook(
    () => {
      const sessions = useSessions();
      const workspaces = useWorkspaces(sessions.sessions);
      const model = useSidebarModel({
        workspaces,
        projects: [],
        view: sessions.sidebarView,
        polledView: sessions.polledSidebarView,
        viewWritable,
        workspaceOrdering: sessions.workspaceOrdering,
        repositoryOrder: sessions.repositoryOrder,
        groupOrder: sessions.groupOrder,
        moveGroup: sessions.moveGroup,
        changeOrdering: sessions.changeOrdering,
        orderingSaving: sessions.orderingSaving,
        changeSidebarView: sessions.changeSidebarView,
        onSharedRead: sessions.onSharedRead,
        refresh: sessions.refresh,
      });
      return { sessions, model };
    },
    { wrapper: PluginUiProvider },
  );
}
type Mounted = ReturnType<typeof mount>["result"];

const headers = (r: Mounted) => r.current.model.nestedGroups.map((n) => n.repo.id);
const rows = (r: Mounted) =>
  r.current.model.nestedGroups.flatMap((n) => n.subgroups.flatMap((g) => g.workspaces.map((v) => v.workspace.id)));

/** Reads the Daemon at `revision`, as the next poll would, and waits for that read to land. */
async function pollAt(r: Mounted, revision: number) {
  daemon.revision = revision;
  const seen = vi.fn();
  server.events.on("response:mocked", seen);
  await act(async () => r.current.sessions.refresh());
  await waitFor(() => expect(seen).toHaveBeenCalled());
  server.events.removeListener("response:mocked", seen);
  // One more turn so the response body is applied.
  await act(async () => {});
}

describe("the shared sidebar view", () => {
  it("shows a pick at once, sends it, and lets no poll older than its receipt undo it", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    let release!: () => void;
    const held = new Promise<void>((r) => (release = r));
    server.use(
      http.patch("*/api/sidebar-view", async ({ request }) => {
        patchView((await request.json()) as Record<string, unknown>);
        await held;
        return HttpResponse.json({ group_by: "project", sort: "name" }, { headers: runtime(5) });
      }),
    );
    act(() => result.current.model.selectSort("name"));
    expect(result.current.model.sort).toBe("name");
    expect(reportFeatureUse).toHaveBeenCalledWith("sort_az");
    await waitFor(() => expect(writes).toEqual([{ method: "PATCH", body: { sort: "name" } }]));

    // A poll while the write is in flight still carries Custom.
    await pollAt(result, 2);
    expect(result.current.model.sort).toBe("name");

    await act(async () => release());
    // A read older than the receipt is not adopted either.
    await pollAt(result, 4);
    expect(result.current.model.sort).toBe("name");

    // Once the Daemon has moved past the receipt, its value wins again.
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    await pollAt(result, 6);
    await waitFor(() => expect(result.current.model.sort).toBe("custom"));
    expect(result.current.model.groupBy).toBe("group");
  });

  it("gives up on a write that never answers, so polls reconcile again", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    server.use(http.patch("*/api/sidebar-view", () => new Promise<never>(() => {})));
    const deadline = new AbortController();
    const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
    let settled = false;
    act(() => void result.current.sessions.changeSidebarView({ sort: "name" }).then(() => (settled = true)));
    await waitFor(() => expect(timeout).toHaveBeenCalledWith(15_000));
    timeout.mockRestore();
    await pollAt(result, 2);
    expect(result.current.model.sort).toBe("name");

    await act(async () => deadline.abort());
    await waitFor(() => expect(settled).toBe(true));
    await pollAt(result, 3);
    await waitFor(() => expect(result.current.model.sort).toBe("custom"));
  });
});

const PICK_KEY = "aoe-web-plugin-sort";
const cost = { pluginId: "p", entryId: "cost" };
const storedPick = () => JSON.parse(localStorage.getItem(PICK_KEY) ?? "null");
const costEntries = () =>
  [
    { plugin_id: "p", slot: "sort-key", id: "cost", payload: { label: "Cost", column: "cost" } },
    ...[
      ["b1", 1],
      ["b2", 2],
      ["a1", 3],
    ].map(([session_id, sort_value]) => ({
      plugin_id: "p",
      slot: "row-column",
      id: "cost",
      session_id,
      payload: { text: String(sort_value), sort_value },
    })),
  ] as PluginUiEntry[];
const sharedCustomRows = ["/r/beta::b2", "/r/beta::b1", "/r/Alpha::a1"];
const costRows = ["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"];

describe("plugin sorts", () => {
  beforeEach(() => {
    pluginEntries = costEntries();
  });

  it("restores the picked plugin sort on mount and forgets it once a built-in sort is picked", async () => {
    const first = mount();
    await waitFor(() => expect(rows(first.result)).toHaveLength(3));
    act(() => first.result.current.model.selectPluginSort(cost));
    expect(storedPick()).toEqual(cost);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    first.unmount();

    const second = mount();
    await waitFor(() => expect(rows(second.result)).toEqual(costRows));
    expect(second.result.current.model.pluginSortRef).toEqual(cost);
    act(() => second.result.current.model.selectSort("custom"));
    expect(storedPick()).toBeNull();
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined());
    second.unmount();

    const third = mount();
    await waitFor(() => expect(rows(third.result)).toEqual(sharedCustomRows));
    expect(third.result.current.model.pluginSortRef).toBeNull();
    act(() => third.result.current.model.selectPluginSort(cost));
    expect(storedPick()).toEqual(cost);
    act(() => third.result.current.model.selectSort("name"));
    expect(storedPick()).toBeNull();
    await waitFor(() => expect(daemon.sidebar_view.sort).toBe("name"));
  });

  it("does not commit for unused sort values and keeps the selected sort reactive", () => {
    const committed = vi.fn();
    let selectPluginSort!: (ref: PluginSortRef) => void;
    let latest!: { pluginSortRef: PluginSortRef | null; rows: string[] };
    const options: Omit<Parameters<typeof useSidebarModel>[0], "workspaces"> = {
      projects: [],
      view: daemon.sidebar_view,
      polledView: daemon.sidebar_view,
      viewWritable: false,
      workspaceOrdering: daemon.workspace_ordering,
      repositoryOrder: daemon.repository_order,
      groupOrder: daemon.group_order,
      moveGroup: vi.fn(),
      changeOrdering: vi.fn(),
      orderingSaving: () => false,
      changeSidebarView: vi.fn(),
      onSharedRead: () => () => {},
      refresh: vi.fn(),
    };
    function Shell() {
      const workspaces = useWorkspaces(daemon.sessions);
      const model = useSidebarModel({ ...options, workspaces });
      selectPluginSort = model.selectPluginSort;
      useLayoutEffect(() => {
        latest = {
          pluginSortRef: model.pluginSortRef,
          rows: model.nestedGroups.flatMap((n) => n.subgroups.flatMap((g) => g.workspaces.map((v) => v.workspace.id))),
        };
        committed();
      });
      return null;
    }
    const child = createElement(Shell);
    const tree = () => createElement(PluginUiProvider, null, child);
    const view = render(tree());
    const publish = (entries: PluginUiEntry[]) => {
      pluginEntries = entries;
      view.rerender(tree());
    };
    const unused = (sort_value: number, plugin_id = "p", id = "other"): PluginUiEntry => ({
      plugin_id,
      slot: "row-column",
      id,
      session_id: "b1",
      payload: { sort_value },
    });
    committed.mockClear();
    publish(
      costEntries().map((entry) => (entry.slot === "row-column" ? { ...entry, payload: { sort_value: 20 } } : entry)),
    );
    expect(committed).not.toHaveBeenCalled();
    expect(latest.rows).toEqual(sharedCustomRows);

    publish([...costEntries(), unused(1), unused(1, "other", "cost")]);
    expect(committed).not.toHaveBeenCalled();
    act(() => selectPluginSort(cost));
    expect(latest.rows).toEqual(costRows);
    committed.mockClear();
    publish([
      ...costEntries(),
      unused(9),
      unused(9, "other", "cost"),
      { plugin_id: "p", slot: "sort-key", id: "unused", payload: { label: "Unused", column: "other" } },
    ]);
    expect(committed).not.toHaveBeenCalled();

    publish(
      costEntries().map((entry) => (entry.session_id === "b1" ? { ...entry, payload: { sort_value: 5 } } : entry)),
    );
    expect(committed).toHaveBeenCalledTimes(1);
    expect(latest.rows).toEqual(["/r/beta::b2", "/r/beta::b1", "/r/Alpha::a1"]);
    committed.mockClear();
    publish(
      costEntries().map((entry) =>
        entry.slot === "sort-key"
          ? { ...entry, payload: { label: "Reverse", column: "cost", direction: "desc" } }
          : entry,
      ),
    );
    expect(committed).toHaveBeenCalledTimes(1);
    expect(latest.rows).toEqual(["/r/Alpha::a1", "/r/beta::b2", "/r/beta::b1"]);
    publish([]);
    expect(latest.pluginSortRef).toBeNull();
    expect(latest.rows).toEqual(sharedCustomRows);
  });

  it("writes no marker where the Daemon refuses view changes", async () => {
    const { result } = mount({ viewWritable: false });
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    act(() => result.current.model.selectPluginSort({ pluginId: "p", entryId: "cost" }));
    expect(result.current.model.pluginSortRef).toEqual({ pluginId: "p", entryId: "cost" });
    act(() => result.current.model.selectSort("custom"));
    await pollAt(result, 2);
    expect(writes).toEqual([]);
  });
});

describe("the shared Custom order", () => {
  it("moves a row next to its target in the shared order under Custom", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/beta::b2", "/r/beta::b1", "/r/Alpha::a1"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", true));
    expect(writes).toEqual([{ method: "PUT", body: { order: ["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"] } }]);
    expect(rows(result)).toEqual(["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"]);
    expect(reportFeatureUse).toHaveBeenCalledWith("row_reorder");
  });

  it("under Name, a row drag freezes the order on screen and switches to Custom without moving anything else", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(writes).toHaveLength(2));
    expect(writes).toEqual([
      {
        method: "PUT",
        body: { order: ["/r/Alpha::a1", "/r/beta::b2", "/r/beta::b1"], repositories: ["/r/Alpha", "/r/beta"] },
      },
      { method: "PATCH", body: { sort: "custom", base_sort: "name" } },
    ]);
    expect(result.current.model.sort).toBe("custom");
    expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]);
    expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b2", "/r/beta::b1"]);
  });

  it("under Name, puts the order back and says so when the switch to Custom fails", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const before = [...daemon.workspace_ordering];
    server.use(
      http.patch("*/api/sidebar-view", async ({ request }) => {
        patchView((await request.json()) as Record<string, unknown>);
        return new HttpResponse(null, { status: 422 });
      }),
    );
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Couldn't switch to Custom, so nothing moved"));
    expect(writes.map((w) => w.method)).toEqual(["PUT", "PATCH", "PUT"]);
    expect(daemon.workspace_ordering).toEqual(before);
    expect(toasts.undo).toEqual([]);
  });

  it("under Name, a drag's switch to Custom waits for its order and refuses another move or sort until it lands", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]));
    let release!: () => void;
    const held = new Promise<void>((r) => (release = r));
    server.use(
      http.put("*/api/workspace-ordering", async ({ request }) => {
        writes.push({ method: "PUT", body: await request.json() });
        await held;
        return HttpResponse.json({}, { headers: runtime(5) });
      }),
    );
    act(() => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(writes).toHaveLength(1));
    expect(result.current.model.sort).toBe("custom");

    act(() => result.current.model.moveRepository("/r/beta", "/r/Alpha", false));
    expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]);

    // A sort picked now would supersede the switch and leave the order it wrote as the Custom order.
    toasts.info.mockClear();
    act(() => result.current.model.selectSort("name"));
    expect(toasts.info).toHaveBeenCalledWith("The last move is still saving");
    expect(result.current.model.sort).toBe("custom");
    await act(async () => release());
    await waitFor(() => expect(writes).toHaveLength(2));
    expect(writes[1]).toEqual({ method: "PATCH", body: { sort: "custom", base_sort: "name" } });
    await pollAt(result, 6);
    expect(result.current.model.sort).toBe("custom");

    act(() => result.current.model.selectSort("name"));
    await waitFor(() => expect(writes).toHaveLength(3));
    expect(writes[2]!.body).toEqual({ sort: "name" });
  });

  it("reads a drop where a nested child shows, not where the order saves it", async () => {
    // Saved [child, other, parent]; nesting shows [other, parent, child].
    const parent = row("p", "/r/beta", "parent");
    const child = { ...row("c", "/r/beta", "child"), parent_session_id: "p" };
    const other = row("o", "/r/beta", "other");
    daemon.sessions = [child, other, parent];
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    const { result } = mount();
    const shown = () => result.current.model.groups.flatMap((g) => g.workspaces.map((v) => v.workspace.id));
    await waitFor(() => expect(shown()).toEqual(["/r/beta::o", "/r/beta::p", "/r/beta::c"]));
    // Dropped below child, which the sidebar passes as its family's parent.
    await act(async () => result.current.model.moveWorkspace("/r/beta::o", "/r/beta::p", true, shown()));
    expect(writes).toEqual([{ method: "PUT", body: { order: ["/r/beta::c", "/r/beta::p", "/r/beta::o"] } }]);
    expect(shown()).toEqual(["/r/beta::p", "/r/beta::c", "/r/beta::o"]);
  });

  it("reads a drop on screen when a row of the list is not saved yet", async () => {
    const parent = row("p", "/r/beta", "parent");
    const child = { ...row("c", "/r/beta", "child"), parent_session_id: "p" };
    const other = row("o", "/r/beta", "other");
    const fresh = row("n", "/r/beta", "new");
    daemon.sessions = [child, other, parent, fresh];
    daemon.workspace_ordering = [child, other, parent].map(wsId);
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    // A row the saved order does not list yet shows first.
    const { result } = mount();
    const shown = () => result.current.model.groups.flatMap((g) => g.workspaces.map((v) => v.workspace.id));
    await waitFor(() => expect(shown()).toEqual(["/r/beta::n", "/r/beta::o", "/r/beta::p", "/r/beta::c"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::o", "/r/beta::p", true, shown()));
    expect(writes).toEqual([
      { method: "PUT", body: { order: ["/r/beta::n", "/r/beta::c", "/r/beta::p", "/r/beta::o"] } },
    ]);
    expect(shown()).toEqual(["/r/beta::n", "/r/beta::p", "/r/beta::c", "/r/beta::o"]);
  });

  it("leaves the saved place of a pinned row alone when a row moves past it on screen", async () => {
    const x = row("x", "/r/beta", "x");
    const y = row("y", "/r/beta", "y");
    const pin = { ...row("pin", "/r/beta", "pin"), pinned_at: "2026-12-17T00:00:00Z" };
    daemon.sessions = [x, y, pin];
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    const { result } = mount();
    const shown = () => result.current.model.groups.flatMap((g) => g.workspaces.map((v) => v.workspace.id));
    await waitFor(() => expect(shown()).toEqual(["/r/beta::pin", "/r/beta::x", "/r/beta::y"]));
    // The sidebar leaves pinned rows out of what it passes.
    await act(async () =>
      result.current.model.moveWorkspace("/r/beta::y", "/r/beta::x", false, ["/r/beta::x", "/r/beta::y"]),
    );
    expect(writes).toEqual([{ method: "PUT", body: { order: ["/r/beta::y", "/r/beta::x", "/r/beta::pin"] } }]);
  });

  it("keeps a pinned row's saved place when a row of the list is not saved yet", async () => {
    const a = row("a", "/r/beta", "a");
    const b = row("b", "/r/beta", "b");
    const pin = { ...row("pin", "/r/beta", "pin"), pinned_at: "2026-12-17T00:00:00Z" };
    const fresh = row("n", "/r/beta", "new");
    daemon.sessions = [a, b, pin, fresh];
    daemon.workspace_ordering = [a, b, pin].map(wsId);
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    const { result } = mount();
    const shown = () => result.current.model.groups.flatMap((g) => g.workspaces.map((v) => v.workspace.id));
    await waitFor(() => expect(shown()).toEqual(["/r/beta::pin", "/r/beta::n", "/r/beta::a", "/r/beta::b"]));
    await act(async () =>
      result.current.model.moveWorkspace("/r/beta::b", "/r/beta::a", false, ["/r/beta::n", "/r/beta::a", "/r/beta::b"]),
    );
    expect(writes).toEqual([
      { method: "PUT", body: { order: ["/r/beta::n", "/r/beta::b", "/r/beta::a", "/r/beta::pin"] } },
    ]);
  });

  it("moves only the dragged row when a filter hides rows between the shown ones", async () => {
    daemon.sessions = ["a", "z1", "z2", "b", "z3", "z4", "c"].map((id) => row(id, "/r/beta", id));
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
    const { result } = mount();
    const ids = (names: string[]) => names.map((n) => `/r/beta::${n}`);
    const shown = () => result.current.model.groups.flatMap((g) => g.workspaces.map((v) => v.workspace.id));
    await waitFor(() => expect(shown()).toHaveLength(7));
    await act(async () => result.current.model.moveWorkspace("/r/beta::c", "/r/beta::a", false, ids(["a", "b", "c"])));
    expect(writes).toEqual([{ method: "PUT", body: { order: ids(["c", "a", "z1", "z2", "b", "z3", "z4"]) } }]);
  });

  it("saves nothing when a drop lands on the dragged row itself", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/beta::b2", "/r/beta::b1", "/r/Alpha::a1"]));
    await act(async () =>
      result.current.model.moveWorkspace("/r/beta::b1", "/r/beta::b1", true, ["/r/beta::b2", "/r/beta::b1"]),
    );
    expect(writes).toEqual([]);
  });

  it("a header drag keeps the place of a saved repository with no header", async () => {
    daemon.repository_order = ["/r/beta", "/r/gone", "/r/Alpha"];
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    await act(async () => result.current.model.moveRepository("/r/Alpha", "/r/beta", false));
    expect(writes[0]!.body).toEqual({ repositories: ["/r/Alpha", "/r/beta", "/r/gone"] });
  });
});

describe("write order", () => {
  it("sends each sort pick only after the previous one answered, so the latest pick lands last", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    const releases = heldWrites("patch", "*/api/sidebar-view");
    act(() => result.current.model.selectSort("name"));
    await waitFor(() => expect(writes).toHaveLength(1));
    act(() => result.current.model.selectGroupBy("group"));
    act(() => result.current.model.selectSort("custom"));
    await pollAt(result, 2);
    expect(writes).toHaveLength(1);

    await act(async () => releases[0]!());
    await waitFor(() => expect(writes).toHaveLength(2));
    await act(async () => releases[1]!());
    await waitFor(() => expect(writes).toHaveLength(3));
    await act(async () => releases[2]!());
    expect(writes.map((w) => w.body)).toEqual([{ sort: "name" }, { group_by: "group" }, { sort: "custom" }]);
    await pollAt(result, 10);
    expect(daemon.sidebar_view).toEqual({ group_by: "group", sort: "custom", changed_by: "web" });
    await waitFor(() => expect(result.current.model.sort).toBe("custom"));
  });
});

describe("Undo", () => {
  it.each(["name", "newest"] as const)(
    "after a drag under %s switched to Custom, puts back the order, the repositories and that sort",
    async (sort) => {
      daemon.sidebar_view = { group_by: "project", sort };
      const before = { order: [...daemon.workspace_ordering], repositories: [...daemon.repository_order] };
      const { result } = mount();
      await waitFor(() => expect(rows(result)).toHaveLength(3));
      const shown = rows(result);
      await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", sort === "newest"));
      await waitFor(() => expect(toasts.undo.map((u) => u.message)).toEqual(["Switched to Custom"]));
      await waitFor(() => expect(writes).toHaveLength(2));
      expect(result.current.model.sort).toBe("custom");
      expect(rows(result)).not.toEqual(shown);

      const { order, repositories } = writes[0]!.body as WorkspaceOrderingPatch;
      const left = { order, repositories };
      await act(async () => void toasts.undo[0]!.run());
      await waitFor(() => expect(writes).toHaveLength(4));
      expect(writes.slice(2)).toEqual([
        { method: "PUT", body: { ...before, base: left, base_sort: "custom" } },
        { method: "PATCH", body: { sort, base_sort: "custom" } },
      ]);
      expect(result.current.model.sort).toBe(sort);
      // Single level: the Undo offers nothing further.
      expect(toasts.undo).toHaveLength(1);
    },
  );
});

describe("Undo after another Client", () => {
  it("is refused with a notice when another Client changed the order before this one read it", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(writes).toHaveLength(2));
    const theirs = [...daemon.workspace_ordering].reverse();
    daemon.workspace_ordering = theirs;
    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Another Client changed the order, so Undo kept it"));
    expect(writes.map((w) => w.method)).toEqual(["PUT", "PATCH", "PUT"]);
    expect(daemon.workspace_ordering).toEqual(theirs);
    expect(daemon.sidebar_view.sort).toBe("custom");
  });

  it("leaves a sort another Client picked while its orders were saving", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => void toasts.undo[0]!.run());
    await waitFor(() => expect(writes).toHaveLength(3));
    daemon.sidebar_view = { group_by: "project", sort: "newest" };
    await act(async () => releases[0]!());
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Another Client changed the order, so Undo kept it"));
    expect(writes[3]).toEqual({ method: "PATCH", body: { sort: "name", base_sort: "custom" } });
    expect(daemon.sidebar_view.sort).toBe("newest");
  });
});

describe("Group headers", () => {
  const grouped = (id: string, group_path: string) =>
    session({ id, title: id, project_path: "/r/one", branch: id, group_path, created_at: "2025-01-01T00:00:00Z" });
  const groupHeaders = (r: Mounted) => r.current.model.groups.map((g) => g.id);

  beforeEach(() => {
    daemon.sessions = ["zeta", "alpha", "mid", "alpha/inner", "loose"].map((path) =>
      grouped(path.replace("/", "-"), path),
    );
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    daemon.group_order = { default: ["zeta", "alpha", "alpha/inner", "mid"] };
    daemon.sidebar_view = { group_by: "group", sort: "custom" };
  });

  it("a drag sends one move carrying the siblings, and refuses another meanwhile", async () => {
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    const releases = heldReorders();
    act(() => result.current.model.moveGroupHeader("mid", "zeta", false));
    // Shown in its new place at once.
    expect(groupHeaders(result)).toEqual(["mid", "zeta", "alpha", "alpha/inner", "loose"]);
    await waitFor(() => expect(writes).toHaveLength(1));
    act(() => result.current.model.moveGroupHeader("zeta", "alpha", true));
    expect(toasts.info).toHaveBeenCalledWith("The last move is still saving");
    await act(async () => releases.shift()!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(writes).toEqual([
      {
        method: "POST",
        body: {
          target: "group",
          group: { profile: "default", path: "mid" },
          direction: "up",
          siblings: ["zeta", "mid", "alpha", "loose"],
        },
      },
    ]);
    await pollAt(result, daemon.revision);
    expect(groupHeaders(result)).toEqual(["mid", "zeta", "alpha", "alpha/inner", "loose"]);
  });

  it("keep their place when a row drag switches Name to Custom, and Undo puts their order back", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const { result } = mount();
    const named = ["alpha", "alpha/inner", "loose", "mid", "zeta"];
    await waitFor(() => expect(groupHeaders(result)).toEqual(named));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(writes).toHaveLength(3));
    expect(writes.slice(1)).toEqual([
      {
        method: "POST",
        body: {
          target: "group",
          group: { profile: "default", path: "alpha" },
          direction: "up",
          siblings: ["loose", "alpha", "mid", "zeta"],
        },
      },
      { method: "PATCH", body: { sort: "custom", base_sort: "name" } },
    ]);
    expect(result.current.model.sort).toBe("custom");
    expect(groupHeaders(result)).toEqual(named);
    await pollAt(result, daemon.revision);
    expect(groupHeaders(result)).toEqual(named);

    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(writes).toHaveLength(6));
    expect(writes[4]).toMatchObject({ method: "POST", body: { group: { path: "zeta" }, base_sort: "custom" } });
    expect(daemon.group_order.default).toEqual(["zeta", "alpha", "alpha/inner", "mid", "loose"]);
    expect(writes[5]).toEqual({ method: "PATCH", body: { sort: "name", base_sort: "custom" } });
  });

  it("are left to another Client that rearranged them before Undo read it, or while it saves", async () => {
    for (const late of [false, true]) {
      daemon.group_order = { default: ["zeta", "alpha", "alpha/inner", "mid"] };
      daemon.sidebar_view = { group_by: "group", sort: "name" };
      writes.length = 0;
      toasts.undo.length = 0;
      const { result, unmount } = mount();
      await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
      await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
      await waitFor(() => expect(toasts.undo).toHaveLength(1));
      await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
      const theirs = ["mid", "zeta", "alpha", "alpha/inner", "loose"];
      const releases = late ? heldWrites("put", "*/api/workspace-ordering") : [];
      if (!late) daemon.group_order.default = [...theirs];
      act(() => void toasts.undo[0]!.run());
      if (late) {
        await waitFor(() => expect(writes).toHaveLength(4));
        daemon.group_order.default = [...theirs];
        await act(async () => releases[0]!());
      }
      await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
      expect(daemon.group_order.default, `late ${late}`).toEqual(theirs);
      expect(daemon.sidebar_view.sort, `late ${late}`).toBe("custom");
      server.resetHandlers();
      unmount();
    }
  });

  it("keep a Group another Client placed when Undo puts their order back", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    daemon.sessions.push(grouped("peer", "peer"));
    daemon.group_order.default = ["peer", ...daemon.group_order.default!];
    await pollAt(result, daemon.revision + 1);
    expect(toasts.undo[0]!.dismissed).toBe(false);

    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    await waitFor(() => expect(daemon.sidebar_view.sort).toBe("name"));
    expect(daemon.group_order.default).toEqual(["peer", "zeta", "alpha", "alpha/inner", "mid", "loose"]);
  });

  it.each([
    [
      "a Group move",
      http.post("*/api/reorder", () => new HttpResponse(null, { status: 500 }), { once: true }),
      ["PUT"],
    ],
    [
      "the sort",
      http.patch("*/api/sidebar-view", () => new HttpResponse(null, { status: 500 }), { once: true }),
      ["PUT", "POST"],
    ],
  ])("leave the orders to the Daemon when %s of a switch from Name may have landed", async (_, handler, sent) => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    server.use(handler);
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() =>
      expect(toasts.info).toHaveBeenCalledWith("Couldn't confirm the switch to Custom; the list shows what saved"),
    );
    expect(writes.map((w) => w.method)).toEqual(sent);
    expect(toasts.undo).toEqual([]);
  });

  it("say nothing moved when every write of a switch from Name was refused", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    server.use(http.put("*/api/workspace-ordering", () => new HttpResponse(null, { status: 422 }), { once: true }));
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Couldn't switch to Custom, so nothing moved"));
    expect(writes).toEqual([]);
  });

  it("refuse a switch from Name that would reorder the Groups of several profiles", async () => {
    for (const [order, refused] of [
      [{ default: ["zeta"], work: ["alpha"] }, true],
      [{ default: ["alpha"], work: ["zeta"] }, false],
    ] as const) {
      writes.length = 0;
      toasts.info.mockClear();
      const [first, second] = Object.keys(order).map((profile) => order[profile as keyof typeof order][0]);
      daemon.sessions = [
        { ...grouped("one", first), profile: "default" },
        { ...grouped("two", first), profile: "default" },
        { ...grouped("three", second), profile: "work" },
      ];
      daemon.workspace_ordering = daemon.sessions.map(wsId);
      daemon.group_order = { ...order };
      daemon.sidebar_view = { group_by: "group", sort: "name" };
      const { result, unmount } = mount();
      await waitFor(() => expect(groupHeaders(result)).toEqual(["alpha", "zeta"]));
      await act(async () => result.current.model.moveWorkspace("/r/one::two", "/r/one::one", false));
      if (refused) {
        expect(toasts.info).toHaveBeenCalledWith("Pick Custom first: the Groups can't keep this order");
        expect(writes).toEqual([]);
        expect(result.current.model.sort).toBe("name");
      } else {
        await waitFor(() => expect(writes.map((w) => w.method)).toEqual(["PUT", "PATCH"]));
        expect(groupHeaders(result)).toEqual(["alpha", "zeta"]);
      }
      unmount();
    }
  });

  it("say why a drop the Daemon can't carry out snaps back", async () => {
    daemon.sessions.push(
      { ...grouped("other-mid", "mid"), profile: "other" },
      { ...grouped("other-only", "theirs"), profile: "other" },
    );
    daemon.group_order.other = ["theirs", "mid"];
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toContain("theirs"));
    for (const [active, over, notice] of [
      ["mid", "zeta", "Groups move only within one profile"],
      ["zeta", "theirs", "Groups move only within one profile"],
    ] as const) {
      act(() => result.current.model.moveGroupHeader(active, over, false));
      expect(toasts.info).toHaveBeenLastCalledWith(notice);
    }
    expect(writes.filter((w) => w.method === "POST")).toEqual([]);

    server.use(http.post("*/api/reorder", () => HttpResponse.json({ status: "at_edge" })));
    act(() => result.current.model.moveGroupHeader("alpha", "zeta", false));
    await waitFor(() => expect(toasts.info).toHaveBeenLastCalledWith("Couldn't move the group there"));
  });

  it("under Repository, take a nested header's profile and siblings from its own Repository", async () => {
    const at = (id: string, repo: string, group_path: string, profile = "default") => ({
      ...session({ id, title: id, project_path: repo, branch: id, group_path, created_at: "2025-01-01T00:00:00Z" }),
      profile,
    });
    daemon.sessions = [
      at("one-a", "/r/one", "a"),
      at("one-c", "/r/one", "c"),
      at("two-b", "/r/two", "b"),
      at("two-a", "/r/two", "a", "work"),
    ];
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    daemon.repository_order = ["/r/one", "/r/two"];
    daemon.group_order = { default: ["a", "b", "c"], work: ["a"] };
    daemon.sidebar_view = { group_by: "project", sort: "custom" };
    const { result } = mount();
    await waitFor(() => expect(result.current.model.nestedGroups).toHaveLength(2));
    // b, shown only under /r/two, keeps its slot.
    act(() => result.current.model.moveGroupHeader("c", "a", false, "/r/one"));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    // The other profile's a under /r/two does not make /r/one's a span two profiles.
    act(() => result.current.model.moveGroupHeader("a", "c", false, "/r/one"));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(toasts.info).not.toHaveBeenCalled();
    expect(writes.map((w) => w.body)).toMatchObject([
      { group: { profile: "default", path: "c" }, siblings: ["a", "c"] },
      { group: { profile: "default", path: "a" } },
    ]);
  });
});

/** Holds each `POST /api/reorder` until released, then moves the Group as the default handler does. */
function heldReorders() {
  const releases: (() => void)[] = [];
  server.use(
    http.post("*/api/reorder", async ({ request }) => {
      const body = (await request.json()) as ReorderBody;
      writes.push({ method: "POST", body });
      await new Promise<void>((r) => releases.push(r));
      reorder(body);
      daemon.revision += 1;
      return HttpResponse.json({ status: "moved", destination: null }, { headers: runtime(daemon.revision) });
    }),
  );
  return releases;
}
