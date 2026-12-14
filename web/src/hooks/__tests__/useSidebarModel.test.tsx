// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginPage, PluginUiEntry, SidebarView, WorkspaceOrderingPatch } from "../../lib/api";
import * as api from "../../lib/api";
import { reportFeatureUse } from "../../lib/featureUse";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import type { SessionResponse } from "../../lib/types";
import { useSidebarModel } from "../app/useSidebarModel";
import { MULTI_REPO_GROUP_ID, SCRATCH_GROUP_ID } from "../useRepoGroups";
import { useSessions } from "../useSessions";
import { useWorkspaces } from "../useWorkspaces";
import { session } from "./fixtures";

let pluginEntries: PluginUiEntry[] = [];
let pluginPages: PluginPage[] | null = [];
vi.mock("../../lib/pluginUiContext", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/pluginUiContext")>()),
  usePluginUiEntries: () => pluginEntries,
  usePluginPages: () => pluginPages,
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
  pluginPages = [];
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
  return renderHook(() => {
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
  });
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

/**
 * Waits until the write `refused` reports failed has settled in the hook. The continuations that record the failure
 * are microtasks after the write's promise, so they have all run once a macrotask passes after it.
 */
async function failedWriteSettled(write: ReturnType<typeof spyViewWrites>, refused: () => boolean) {
  await waitFor(() => expect(refused()).toBe(true));
  expect(write).toHaveBeenCalled();
  await act(async () => {
    await write.mock.results.at(-1)?.value;
    await new Promise((r) => setTimeout(r, 0));
  });
}

function spyViewWrites() {
  return vi.spyOn(api, "updateSidebarView");
}

describe("the shared sidebar view", () => {
  it("adopts a grouping and sort another Client picks on the next poll", async () => {
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    await pollAt(result, 2);
    await waitFor(() => expect(result.current.model.groupBy).toBe("group"));
    expect(result.current.model.sort).toBe("name");
  });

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

  it("ignores a read from before a restart that a write's receipt already reported", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    let release!: () => void;
    const held = new Promise<void>((r) => (release = r));
    const stale = { ...daemon, sidebar_view: { ...daemon.sidebar_view } };
    server.use(
      http.get("*/api/sessions", async () => {
        await held;
        return HttpResponse.json({ ...stale, sessions: stale.sessions }, { headers: runtime(9) });
      }),
      http.patch("*/api/sidebar-view", () =>
        HttpResponse.json({}, { headers: { "aoe-runtime-epoch": "reboot", "aoe-runtime-revision": "1" } }),
      ),
    );
    // The stale read would put back a grouping and sort this Client never picked.
    stale.sidebar_view = { group_by: "group", sort: "custom" };
    // A failed read first, so the held read's commit shows as the error clearing even when it is rejected.
    server.use(http.get("*/api/sessions", () => new HttpResponse(null, { status: 500 }), { once: true }));
    act(() => void result.current.sessions.refresh());
    await waitFor(() => expect(result.current.sessions.error).toBe(true));
    const reads: string[] = [];
    const listen = ({ request }: { request: Request }) => {
      if (request.method === "GET" && new URL(request.url).pathname === "/api/sessions") reads.push(request.url);
    };
    server.events.on("request:start", listen);
    act(() => void result.current.sessions.refresh());
    await waitFor(() => expect(reads).toHaveLength(1));
    server.events.removeListener("request:start", listen);
    await act(async () => result.current.sessions.changeSidebarView({ sort: "name" }));
    await act(async () => release());
    await waitFor(() => expect(result.current.sessions.error).toBe(false));
    expect(result.current.model.sort).toBe("name");
    expect(result.current.model.groupBy).toBe("project");
  });

  it("puts a failed pick back on the next poll", async () => {
    server.use(http.patch("*/api/sidebar-view", () => new HttpResponse(null, { status: 500 })));
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.selectGroupBy("group"));
    expect(reportFeatureUse).toHaveBeenCalledWith("group_by_manual");
    await pollAt(result, 2);
    await waitFor(() => expect(result.current.model.groupBy).toBe("project"));
  });
});

describe("another Client's view change", () => {
  it.each<[string, Partial<SidebarView>, string | null]>([
    ["a TUI sort that moves the rows", { sort: "name", changed_by: "tui" }, "Sort changed in the TUI"],
    [
      "a TUI grouping and sort",
      { group_by: "group", sort: "name", changed_by: "tui" },
      "Grouping and sort changed in the TUI",
    ],
    ["another browser's sort", { sort: "name", changed_by: "web" }, null],
    ["a sort that moves nothing", { sort: "newest", changed_by: "tui" }, null],
  ])("says why the list moved only when it did: %s", async (_, change, notice) => {
    // Custom and Newest first both put beta's header first; Name puts Alpha first.
    daemon.sessions = [row("b1", "/r/beta", "alpha", "2025-01-02T00:00:00Z"), row("a1", "/r/Alpha", "mike")];
    daemon.workspace_ordering = daemon.sessions.map(wsId);
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(2));
    daemon.sidebar_view = { ...daemon.sidebar_view, ...change };
    await pollAt(result, 2);
    // Silence counts only once the list shows the new view.
    await waitFor(() =>
      expect([result.current.model.groupBy, result.current.model.sort]).toEqual([
        change.group_by ?? "project",
        change.sort ?? "custom",
      ]),
    );
    expect(toasts.info.mock.calls).toEqual(notice ? [[notice]] : []);
  });

  it("names the TUI for a change it made while this browser's write held the list", async () => {
    // Custom puts mike first and Name puts alpha first, under either grouping.
    daemon.sessions = [row("b1", "/r/beta", "alpha"), row("a1", "/r/Alpha", "mike")];
    daemon.workspace_ordering = ["/r/Alpha::a1", "/r/beta::b1"];
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(2));
    let release!: () => void;
    const held = new Promise<void>((r) => (release = r));
    server.use(
      http.patch("*/api/sidebar-view", async ({ request }) => {
        daemon.sidebar_view = patchView((await request.json()) as Record<string, unknown>);
        daemon.revision = 2;
        await held;
        return HttpResponse.json(daemon.sidebar_view, { headers: runtime(2) });
      }),
    );
    act(() => result.current.model.selectGroupBy("group"));
    await waitFor(() => expect(daemon.revision).toBe(2));
    // The TUI changes the sort before this browser has its receipt, so the read is held off the list.
    daemon.sidebar_view = { ...daemon.sidebar_view, sort: "name", changed_by: "tui" };
    await pollAt(result, 3);
    expect(result.current.model.sort).toBe("custom");
    await act(async () => release());
    await pollAt(result, 4);
    await waitFor(() => expect(result.current.model.sort).toBe("name"));
    expect(toasts.info.mock.calls).toEqual([["Sort changed in the TUI"]]);
  });

  it("does not blame the TUI for this browser's refused pick falling back", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "custom", changed_by: "tui" };
    server.use(http.patch("*/api/sidebar-view", () => new HttpResponse(null, { status: 500 })));
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    const before = rows(result);
    await act(async () => result.current.model.selectSort("name"));
    await waitFor(() => expect(rows(result)).not.toEqual(before));
    await pollAt(result, 2);
    await waitFor(() => expect(rows(result)).toEqual(before));
    expect(toasts.info.mock.calls).toEqual([]);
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

  it("marks a plugin sort on the Daemon and clears it when a built-in sort is picked", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    act(() => result.current.model.selectPluginSort({ pluginId: "p", entryId: "cost" }));
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    // Back to the shared sort it was layered over.
    act(() => result.current.model.selectSort("custom"));
    await waitFor(() => expect(writes).toHaveLength(2));
    act(() => result.current.model.selectPluginSort({ pluginId: "p", entryId: "cost" }));
    act(() => result.current.model.selectSort("name"));
    await waitFor(() => expect(writes).toHaveLength(4));
    expect(writes.map((w) => w.body)).toEqual([
      { web_plugin_sort: "Cost" },
      { web_plugin_sort: null },
      { web_plugin_sort: "Cost" },
      { sort: "name" },
    ]);
    expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined();
  });

  it("clears this browser's marker when its page unloads or the plugin goes away", async () => {
    const { result, rerender } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    act(() => result.current.model.selectPluginSort({ pluginId: "p", entryId: "cost" }));
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBe("Cost");
    const sent = vi.spyOn(globalThis, "fetch");
    window.dispatchEvent(new Event("pagehide"));
    expect(sent.mock.calls.map(([url, init]) => [url, init?.keepalive])).toEqual([["/api/sidebar-view", true]]);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined());
    sent.mockRestore();
    daemon.sidebar_view.web_plugin_sort = "Cost";

    pluginEntries = [];
    rerender();
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined());
    expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBeNull();
  });

  it.each<[string, string | undefined, boolean]>([
    ["clears a marker this tab set before a reload", "Cost", true],
    ["leaves another browser's marker", "Tokens", false],
    ["writes nothing when the Daemon dropped it", undefined, false],
  ])("on load %s", async (_, onDaemon, cleared) => {
    sessionStorage.setItem("aoe-web-plugin-sort-marker", "Cost");
    daemon.sidebar_view = { ...daemon.sidebar_view, web_plugin_sort: onDaemon };
    pluginPages = null;
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await pollAt(result, 2);
    expect(writes.map((w) => w.body)).toEqual(cleared ? [{ web_plugin_sort: null }] : []);
    expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBeNull();
  });

  it.each<[string, boolean, number]>([
    ["applies the pick and sets its marker once its entry arrives, never clearing it", true, 0],
    [
      "clears the marker once the first plugin fetch lands without the entry, and applies the pick when it appears",
      false,
      1,
    ],
  ])("on load with a stored pick, %s", async (_, entryArrives, clears) => {
    localStorage.setItem(PICK_KEY, JSON.stringify(cost));
    sessionStorage.setItem("aoe-web-plugin-sort-marker", "Cost");
    daemon.sidebar_view = { ...daemon.sidebar_view, web_plugin_sort: "Cost" };
    const entries = pluginEntries;
    pluginEntries = [];
    pluginPages = null;
    const { result, rerender } = mount();
    await waitFor(() => expect(rows(result)).toEqual(sharedCustomRows));
    expect(result.current.model.pluginSortRef).toBeNull();
    await pollAt(result, daemon.revision + 1);
    expect(writes).toEqual([]);
    pluginEntries = entryArrives ? entries : [];
    pluginPages = [];
    rerender();
    await pollAt(result, daemon.revision + 1);
    const cleared = writes.filter((w) => (w.body as { web_plugin_sort?: unknown }).web_plugin_sort === null);
    expect(cleared).toHaveLength(clears);
    expect(daemon.sidebar_view.web_plugin_sort).toBe(entryArrives ? "Cost" : undefined);
    expect(result.current.model.pluginSortRef).toEqual(entryArrives ? cost : null);
    expect(rows(result)).toEqual(entryArrives ? costRows : sharedCustomRows);
    pluginEntries = entries;
    rerender();
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    expect(rows(result)).toEqual(costRows);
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

  it.each([
    ["not JSON", "{"],
    ["null", "null"],
    ["no pluginId", '{"entryId":"cost"}'],
    ["a numeric pluginId", '{"pluginId":1,"entryId":"cost"}'],
    ["a null entryId", '{"pluginId":"p","entryId":null}'],
  ])("ignores a stored pick that is %s and replaces it on the next pick", async (_, stored) => {
    localStorage.setItem(PICK_KEY, stored);
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(sharedCustomRows));
    expect(result.current.model.pluginSortRef).toBeNull();
    act(() => result.current.model.selectPluginSort(cost));
    expect(storedPick()).toEqual(cost);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
  });

  it("restores the pick in a normal window but not in a focus window, which sets no marker and clears none on close", async () => {
    localStorage.setItem(PICK_KEY, JSON.stringify(cost));
    const url = window.location.href;
    const normal = mount();
    await waitFor(() => expect(normal.result.current.model.pluginSortRef).toEqual(cost));
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    normal.unmount();
    sessionStorage.clear();
    delete daemon.sidebar_view.web_plugin_sort;
    writes.length = 0;

    window.history.replaceState(null, "", "/session/x?focus=1");
    try {
      const focus = mount();
      await waitFor(() => expect(rows(focus.result)).toHaveLength(3));
      await pollAt(focus.result, daemon.revision + 1);
      expect(focus.result.current.model.pluginSortRef).toBeNull();
      expect(rows(focus.result)).toEqual(sharedCustomRows);
      expect(writes).toEqual([]);
      expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBeNull();
      const sent = vi.spyOn(globalThis, "fetch");
      window.dispatchEvent(new Event("pagehide"));
      expect(sent).not.toHaveBeenCalled();
      sent.mockRestore();
    } finally {
      window.history.replaceState(null, "", url);
    }
  });

  it("shows the Daemon's grouping on the first read when a restored pick applies before it", async () => {
    localStorage.setItem(PICK_KEY, JSON.stringify(cost));
    daemon.sidebar_view = { group_by: "group", sort: "newest" };
    let asked = () => {};
    const requested = new Promise<void>((r) => (asked = r));
    let answer = () => {};
    const held = new Promise<void>((r) => (answer = r));
    server.use(
      http.get(
        "*/api/sessions",
        async () => {
          const response = servedSessions();
          asked();
          await held;
          return response;
        },
        { once: true },
      ),
    );
    const { result } = mount();
    await requested;
    expect(result.current.model.pluginSortRef).toEqual(cost);
    expect(writes).toEqual([]);
    answer();
    await waitFor(() => expect(result.current.sessions.sessions).toHaveLength(3));
    expect(result.current.model.groupBy).toBe("group");
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
  });

  it("retries a marker write that failed on the next read", async () => {
    let refused = false;
    server.use(
      http.patch(
        "*/api/sidebar-view",
        () => {
          refused = true;
          return new HttpResponse(null, { status: 500 });
        },
        { once: true },
      ),
    );
    const write = spyViewWrites();
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    act(() => result.current.model.selectPluginSort({ pluginId: "p", entryId: "cost" }));
    await failedWriteSettled(write, () => refused);
    expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined();
    await pollAt(result, 2);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
  });

  it("sets the marker again once after another page clears it, and leaves another label's marker", async () => {
    const write = spyViewWrites();
    const settled = () =>
      act(async () => {
        await write.mock.results.at(-1)?.value;
        await new Promise((r) => setTimeout(r, 0));
      });
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    act(() => result.current.model.selectPluginSort(cost));
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    await settled();
    await pollAt(result, daemon.revision + 1);
    expect(writes).toEqual([{ method: "PATCH", body: { web_plugin_sort: "Cost" } }]);

    daemon.sidebar_view = { ...daemon.sidebar_view, web_plugin_sort: "Tokens" };
    await pollAt(result, daemon.revision + 1);
    expect(writes).toHaveLength(1);
    expect(daemon.sidebar_view.web_plugin_sort).toBe("Tokens");

    const { web_plugin_sort: _, ...cleared } = daemon.sidebar_view;
    daemon.sidebar_view = cleared;
    await pollAt(result, daemon.revision + 1);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost"));
    await settled();
    await pollAt(result, daemon.revision + 1);
    expect(writes).toEqual([
      { method: "PATCH", body: { web_plugin_sort: "Cost" } },
      { method: "PATCH", body: { web_plugin_sort: "Cost" } },
    ]);
  });

  it("retries a failed clear of a marker this tab set before a reload", async () => {
    sessionStorage.setItem("aoe-web-plugin-sort-marker", "Cost");
    daemon.sidebar_view = { ...daemon.sidebar_view, web_plugin_sort: "Cost" };
    let refused = false;
    server.use(
      http.patch(
        "*/api/sidebar-view",
        () => {
          refused = true;
          return new HttpResponse(null, { status: 500 });
        },
        { once: true },
      ),
    );
    const write = spyViewWrites();
    const { result } = mount();
    await failedWriteSettled(write, () => refused);
    expect(daemon.sidebar_view.web_plugin_sort).toBe("Cost");
    expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBe("Cost");
    await pollAt(result, 2);
    await waitFor(() => expect(daemon.sidebar_view.web_plugin_sort).toBeUndefined());
    await waitFor(() => expect(sessionStorage.getItem("aoe-web-plugin-sort-marker")).toBeNull());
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

describe("sorts", () => {
  it("orders rows by title and headers by name under Name, ignoring case", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]));
    expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]);
  });

  it("orders rows newest first and headers by their newest live session under Newest first", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "newest" };
    daemon.repository_order = ["/r/Alpha", "/r/beta"];
    daemon.workspace_ordering = ["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"];
    // An archived session does not lift its header, as in the TUI.
    daemon.sessions.push({
      ...row("a2", "/r/Alpha", "old", "2025-02-01T00:00:00Z"),
      archived_at: "2025-02-02T00:00:00Z",
    });
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    expect(rows(result)).toEqual(["/r/beta::b2", "/r/beta::b1", "/r/Alpha::a1", "/r/Alpha::a2"]);
  });

  it("follows the shared Custom order and puts a never-moved header on top, newest first", async () => {
    daemon.repository_order = ["/r/Alpha"];
    daemon.workspace_ordering = ["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"];
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    expect(rows(result)).toEqual(["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"]);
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

  it("under Name, a failed ordering write leaves the sort on Name", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    server.use(http.put("*/api/workspace-ordering", () => new HttpResponse(null, { status: 500 })));
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await pollAt(result, 2);
    await waitFor(() => expect(result.current.model.sort).toBe("name"));
    expect(writes).toEqual([]);
    expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]);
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

  it("under Name, a drag's switch to Custom keeps a sort another Client picked while its order saved", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toEqual(["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"]));
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(writes).toHaveLength(1));
    daemon.sidebar_view = { group_by: "project", sort: "newest" };
    await act(async () => releases.shift()!());
    await waitFor(() => expect(writes).toHaveLength(3));
    expect(writes[1]).toEqual({ method: "PATCH", body: { sort: "custom", base_sort: "name" } });
    await act(async () => releases.shift()!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(daemon.sidebar_view.sort).toBe("newest");
  });

  it("under Name, a header drag freezes the rows too and moves only that header", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]));
    await act(async () => result.current.model.moveRepository("/r/beta", "/r/Alpha", false));
    await waitFor(() => expect(writes).toHaveLength(2));
    expect(writes[0]!.body).toEqual({
      order: ["/r/Alpha::a1", "/r/beta::b1", "/r/beta::b2"],
      repositories: ["/r/beta", "/r/Alpha"],
    });
    expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]);
    expect(rows(result)).toEqual(["/r/beta::b1", "/r/beta::b2", "/r/Alpha::a1"]);
  });

  it("a header drag keeps the place of a saved repository with no header", async () => {
    daemon.repository_order = ["/r/beta", "/r/gone", "/r/Alpha"];
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    await act(async () => result.current.model.moveRepository("/r/Alpha", "/r/beta", false));
    expect(writes[0]!.body).toEqual({ repositories: ["/r/Alpha", "/r/beta", "/r/gone"] });
  });

  it("a drag of the Scratch or Multi-repo header writes nothing", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]));
    for (const id of [SCRATCH_GROUP_ID, MULTI_REPO_GROUP_ID]) {
      act(() => result.current.model.moveRepository(id, "/r/beta", false));
      act(() => result.current.model.moveRepository("/r/beta", id, true));
    }
    expect(result.current.sessions.orderingSaving()).toBe(false);
    expect(writes).toEqual([]);
    expect(result.current.model.sort).toBe("name");
  });

  it("a header drag under Custom writes only the repository order", async () => {
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    await act(async () => result.current.model.moveRepository("/r/Alpha", "/r/beta", false));
    expect(writes).toEqual([{ method: "PUT", body: { repositories: ["/r/Alpha", "/r/beta"] } }]);
    expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]);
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

  it("sends each ordering write after the previous one answered", async () => {
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => void result.current.sessions.changeOrdering({ repositories: ["/r/Alpha", "/r/beta"] }));
    act(() => void result.current.sessions.changeOrdering({ order: [], repositories: [] }));
    await waitFor(() => expect(writes).toHaveLength(1));
    await pollAt(result, 2);
    expect(writes).toHaveLength(1);
    await act(async () => releases[0]!());
    await waitFor(() => expect(writes).toHaveLength(2));
    await act(async () => releases[1]!());
    expect(writes.map((w) => w.body)).toEqual([
      { repositories: ["/r/Alpha", "/r/beta"] },
      { order: [], repositories: [] },
    ]);
    expect(daemon.repository_order).toEqual([]);
  });

  it("refuses a move while the last move is saving, with a notice", async () => {
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/beta", "/r/Alpha"]));
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => result.current.model.moveRepository("/r/Alpha", "/r/beta", false));
    await waitFor(() => expect(writes).toHaveLength(1));
    act(() => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", true));
    expect(toasts.info).toHaveBeenCalledWith("The last move is still saving");
    expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]);
    await act(async () => releases[0]!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(writes).toHaveLength(1);
    expect(toasts.undo).toEqual([]);
    act(() => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", true));
    await waitFor(() => expect(writes).toHaveLength(2));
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

  it("is held while a write is saving", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(writes).toHaveLength(2));

    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => void result.current.sessions.changeOrdering({ repositories: ["/r/beta"] }));
    await waitFor(() => expect(writes).toHaveLength(3));
    let kept: boolean | void = undefined;
    act(() => void (kept = toasts.undo[0]!.run()));
    expect(kept).toBe(false);
    expect(toasts.info).toHaveBeenCalledWith("The last move is still saving");
    await act(async () => releases[0]!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
  });

  it("is dropped by the next order change, and not offered when the write fails", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(headers(result)).toEqual(["/r/Alpha", "/r/beta"]));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    await act(async () => result.current.model.moveRepository("/r/beta", "/r/Alpha", false));
    await waitFor(() => expect(toasts.undo[0]!.dismissed).toBe(true));

    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    act(() => result.current.model.selectSort("name"));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    server.use(http.put("*/api/workspace-ordering", () => new HttpResponse(null, { status: 500 })));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(toasts.undo).toHaveLength(1);
  });
});

describe("Undo after another Client", () => {
  it("survives the read of its own write, and is dropped once a read shows another Client's change", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await pollAt(result, daemon.revision);
    expect(toasts.undo[0]!.dismissed).toBe(false);
    daemon.repository_order = ["/r/beta", "/r/Alpha"];
    await pollAt(result, daemon.revision + 1);
    await waitFor(() => expect(toasts.undo[0]!.dismissed).toBe(true));
  });

  it("puts back only the lists its change wrote", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const before = [...daemon.workspace_ordering];
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(writes).toHaveLength(2));
    const order = (writes[0]!.body as WorkspaceOrderingPatch).order!;
    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(writes).toHaveLength(4));
    expect(writes[2]).toEqual({
      method: "PUT",
      body: { order: before, base: { order, repositories: daemon.repository_order }, base_sort: "custom" },
    });
  });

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

  it("is refused, keeping the newer choice, when another Client picked a sort before this one read it", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(writes).toHaveLength(2));
    const order = [...daemon.workspace_ordering];
    daemon.sidebar_view = { group_by: "project", sort: "newest" };
    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Another Client changed the order, so Undo kept it"));
    expect(writes.map((w) => w.method)).toEqual(["PUT", "PATCH", "PUT"]);
    expect(daemon.workspace_ordering).toEqual(order);
    expect(daemon.sidebar_view.sort).toBe("newest");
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

  it("says so when its restore fails", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    server.use(http.put("*/api/workspace-ordering", () => new HttpResponse(null, { status: 422 })));
    await act(async () => void toasts.undo[0]!.run());
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Couldn't undo; part of the change may have saved"));
  });

  it("is withdrawn when the sidebar model is torn down", async () => {
    daemon.sidebar_view = { group_by: "project", sort: "name" };
    const { result, unmount } = mount();
    await waitFor(() => expect(rows(result)).toHaveLength(3));
    await act(async () => result.current.model.moveWorkspace("/r/beta::b2", "/r/beta::b1", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    unmount();
    expect(toasts.undo[0]!.dismissed).toBe(true);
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

  it("follow the Daemon's Group order under Custom, unlisted ones after by name, and A to Z under Name", async () => {
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toEqual(["zeta", "alpha", "alpha/inner", "mid", "loose"]));
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    await pollAt(result, 2);
    await waitFor(() => expect(groupHeaders(result)).toEqual(["alpha", "alpha/inner", "loose", "mid", "zeta"]));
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

  it("drop the Undo when the first read shows another Client rearranged them", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    daemon.group_order.default = ["zeta", "mid", "alpha", "alpha/inner", "loose"];
    await pollAt(result, daemon.revision + 1);
    await waitFor(() => expect(toasts.undo[0]!.dismissed).toBe(true));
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

  it("are left alone by Undo once another Client picks a sort after its orders saved", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(toasts.undo).toHaveLength(1));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    const arranged = [...daemon.group_order.default!];
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => void toasts.undo[0]!.run());
    await waitFor(() => expect(writes).toHaveLength(4));
    // The ordering write saw Custom; the sort changes before the Group move that follows it.
    daemon.sidebar_view = { group_by: "group", sort: "newest" };
    await act(async () => releases.shift()!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(writes[4]).toMatchObject({ method: "POST", body: { base_sort: "custom" } });
    expect(daemon.group_order.default).toEqual(arranged);
    expect(daemon.sidebar_view.sort).toBe("newest");
  });

  it("are put back only from the order a switch's landed moves left, when the sort then fails", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const before = [...daemon.group_order.default!];
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    const releases = heldWrites("put", "*/api/workspace-ordering");
    act(() => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(writes).toHaveLength(1));
    daemon.sidebar_view = { group_by: "group", sort: "newest" };
    await act(async () => releases.shift()!());
    await waitFor(() => expect(writes.map((w) => w.method)).toEqual(["PUT", "POST", "PATCH", "PUT"]));
    const arranged = [...daemon.group_order.default!];
    expect(writes[3]!.body).toMatchObject({ base_groups: { default: arranged } });
    await act(async () => releases.shift()!());
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    expect(writes[4]).toMatchObject({ method: "POST", body: { base: arranged } });
    expect(daemon.group_order.default).toEqual([...before, "loose"]);
    expect(daemon.sidebar_view.sort).toBe("newest");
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

  it("put the order back when a Group move fails during a switch from Name", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const before = [...daemon.workspace_ordering];
    server.use(http.post("*/api/reorder", () => new HttpResponse(null, { status: 422 }), { once: true }));
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    await act(async () => result.current.model.moveWorkspace("/r/one::zeta", "/r/one::mid", false));
    await waitFor(() => expect(toasts.info).toHaveBeenCalledWith("Couldn't switch to Custom, so nothing moved"));
    // The failed move left the Groups as they were, so only the rows go back, conditioned on those Groups.
    expect(writes.map((w) => w.method)).toEqual(["PUT", "PUT"]);
    expect(writes[1]!.body).toMatchObject({ base_groups: { default: ["zeta", "alpha", "alpha/inner", "mid"] } });
    expect(daemon.workspace_ordering).toEqual(before);
    expect(toasts.undo).toEqual([]);
    await pollAt(result, daemon.revision);
    expect(result.current.model.sort).toBe("name");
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

  it("under Repository and Name, a drag switches to Custom whatever Groups are named after their repository", async () => {
    const at = (id: string, repo: string, group_path: string) =>
      session({ id, title: id, project_path: repo, branch: id, group_path, created_at: "2025-01-01T00:00:00Z" });
    for (const [name, sessions] of [
      [
        "a headerless Group with a shown child",
        [
          at("f1", "/r/repo-a", "feature"),
          at("f2", "/r/repo-a", "feature"),
          at("own", "/r/repo-a", "repo-a"),
          at("sub", "/r/repo-a", "repo-a/sub"),
        ],
      ],
      [
        "a headerless Group in one repository and a header in another",
        [
          at("f1", "/r/repo-a", "alpha"),
          at("f2", "/r/repo-a", "alpha"),
          at("own", "/r/repo-a", "repo-a"),
          at("b-alpha", "/r/repo-b", "alpha"),
          at("b-own", "/r/repo-b", "repo-a"),
        ],
      ],
    ] as const) {
      writes.length = 0;
      toasts.info.mockClear();
      daemon.sessions = [...sessions];
      daemon.workspace_ordering = daemon.sessions.map(wsId);
      daemon.repository_order = ["/r/repo-a", "/r/repo-b"];
      daemon.group_order = {};
      daemon.sidebar_view = { group_by: "project", sort: "name" };
      const { result, unmount } = mount();
      await waitFor(() => expect(rows(result)).toHaveLength(sessions.length));
      await act(async () => result.current.model.moveWorkspace("/r/repo-a::f2", "/r/repo-a::f1", false));
      await waitFor(() => expect(result.current.model.sort).toBe("custom"));
      expect(toasts.info, name).not.toHaveBeenCalled();
      unmount();
    }
  });

  it("follow their newest session under Newest first, a parent before its children", async () => {
    const at = { mid: "05", "alpha/inner": "04", zeta: "03", loose: "02", alpha: "01" };
    daemon.sessions = daemon.sessions.map((s) => ({
      ...s,
      created_at: `2025-01-${at[s.group_path as keyof typeof at]}T00:00:00Z`,
    }));
    daemon.sidebar_view = { group_by: "group", sort: "newest" };
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toEqual(["mid", "alpha", "alpha/inner", "zeta", "loose"]));
  });

  it("under Name, a drag switches to Custom from the headers on screen, then moves the header", async () => {
    daemon.sidebar_view = { group_by: "group", sort: "name" };
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toEqual(["alpha", "alpha/inner", "loose", "mid", "zeta"]));
    await act(async () => result.current.model.moveGroupHeader("zeta", "alpha", false));
    await waitFor(() => expect(writes.map((w) => w.method)).toEqual(["PUT", "POST", "POST", "PATCH"]));
    expect(writes[2]).toMatchObject({ body: { group: { path: "zeta" }, direction: "up" } });
    expect(result.current.model.sort).toBe("custom");
    expect(groupHeaders(result)).toEqual(["zeta", "alpha", "alpha/inner", "loose", "mid"]);
    await pollAt(result, daemon.revision);
    expect(groupHeaders(result)).toEqual(["zeta", "alpha", "alpha/inner", "loose", "mid"]);
    expect(toasts.undo.map((u) => u.message)).toEqual(["Switched to Custom"]);
  });

  it("are not moved across parents", async () => {
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toHaveLength(5));
    act(() => result.current.model.moveGroupHeader("alpha/inner", "zeta", false));
    expect(toasts.info).toHaveBeenLastCalledWith("Couldn't move the group there");
    expect(writes.filter((w) => w.method === "POST")).toEqual([]);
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

  it("count only the dragged profile's Groups as siblings", async () => {
    daemon.sessions.push({ ...grouped("other-only", "aaa"), profile: "other" });
    daemon.group_order.other = ["aaa"];
    server.use(
      http.post("*/api/reorder", async ({ request }) => {
        writes.push({ method: "POST", body: await request.json() });
        daemon.revision += 1;
        return HttpResponse.json({ status: "moved", destination: null }, { headers: runtime(daemon.revision) });
      }),
    );
    const { result } = mount();
    await waitFor(() => expect(groupHeaders(result)).toContain("aaa"));
    act(() => result.current.model.moveGroupHeader("zeta", "loose", true));
    await waitFor(() => expect(result.current.sessions.orderingSaving()).toBe(false));
    // The other profile's aaa is not a sibling.
    expect(writes.filter((w) => w.method === "POST").map((w) => (w.body as ReorderBody).siblings)).toEqual([
      ["alpha", "mid", "zeta", "loose"],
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
