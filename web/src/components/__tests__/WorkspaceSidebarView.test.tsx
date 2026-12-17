// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import { buildNestedSidebarGroups, buildSessionGroups } from "../../lib/sidebarGroups";
import { compareWorkspacesByCustomOrder } from "../../lib/sidebarSort";
import type { RepoGroup, SessionResponse, Workspace } from "../../lib/types";
import type { PluginPage, PluginUiEntry } from "../../lib/api";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

const plugin = vi.hoisted(() => ({ entries: [] as PluginUiEntry[], pages: null as PluginPage[] | null }));
vi.mock("../../lib/pluginUiContext", async (importActual) => ({
  ...(await importActual<typeof import("../../lib/pluginUiContext")>()),
  usePluginUiEntries: () => plugin.entries,
  usePluginPages: () => plugin.pages,
}));
const tally = vi.hoisted(() => ({ spy: null as null | ReturnType<typeof vi.fn> }));
vi.mock("../../lib/pluginUi", async (importActual) => {
  const actual = await importActual<typeof import("../../lib/pluginUi")>();
  tally.spy = vi.fn(actual.tallyFacetValues);
  return { ...actual, tallyFacetValues: tally.spy };
});

type Props = React.ComponentProps<typeof WorkspaceSidebar>;

const ws = (id: string, over: Partial<SessionResponse> = {}): Workspace =>
  makeWorkspace(id, [makeSession({ id: `s-${id}`, title: id, project_path: "/repo-a", group_path: "", ...over })], {
    projectPath: "/repo-a",
  });

function renderSidebar(workspaces: Workspace[], over: Partial<Props> = {}) {
  const props = sidebarProps(workspaces, over);
  render(
    <SessionActionProvider
      sessions={workspaces.flatMap((w) => w.sessions)}
      runtimeEpoch="boot"
      observedById={{}}
      onSessionMutation={() => {}}
    >
      <WorkspaceSidebar {...props} />
    </SessionActionProvider>,
  );
  return props;
}

const toggle = () => screen.getByTestId("sidebar-view-toggle");
const openMenu = () => {
  fireEvent.click(toggle());
  return screen.getByRole("menu", { name: "List options" });
};
/** The filter row opens from the List options menu. */
const toggleFilter = () => {
  fireEvent.click(toggle());
  fireEvent.click(screen.getByTestId("sidebar-filter-toggle"));
};
const titles = () => screen.queryAllByTestId("sidebar-session-row").map((r) => r.textContent ?? "");

beforeEach(() => {
  stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  plugin.entries = [];
  plugin.pages = null;
});

it("lists plugin pages in the phone drawer only", () => {
  plugin.pages = [{ plugin_id: "acme.kit", id: "board", title: "Board", icon: "kanban", url: "/p", capabilities: [] }];
  renderSidebar([ws("a")]);
  expect(screen.queryByRole("navigation", { name: "Plugin pages" })).toBeNull();
  cleanup();
  renderSidebar([ws("a")], { drawer: true });
  const nav = screen.getByRole("navigation", { name: "Plugin pages" });
  expect(within(nav).getByRole("button", { name: "Board" })).toBeTruthy();
});

describe("the sidebar view button", () => {
  it.each<[Partial<Props>, string, string]>([
    [{ groupBy: "project", sort: "custom" }, "project", "custom"],
    [{ groupBy: "group", sort: "name" }, "group", "name"],
    [{ groupBy: "project", sort: "newest" }, "project", "newest"],
  ])("marks the grouping and sort on the trigger %j", (over, groupBy, sort) => {
    renderSidebar([ws("a")], over);
    expect([toggle().getAttribute("data-group-by"), toggle().getAttribute("data-sort")]).toEqual([groupBy, sort]);
  });

  it("offers both groupings and the four sorts as radios and reports a pick", () => {
    const onGroupByChange = vi.fn();
    const onSortChange = vi.fn();
    renderSidebar([ws("a")], { groupBy: "project", sort: "custom", onGroupByChange, onSortChange });
    const menu = openMenu();
    const group = within(within(menu).getByRole("group", { name: "Group by" })).getAllByRole("menuitemradio");
    expect(group.map((r) => [r.textContent, r.getAttribute("aria-checked")])).toEqual([
      ["Repository", "true"],
      ["Groups", "false"],
    ]);
    const sort = within(within(menu).getByRole("group", { name: "Sort by" })).getAllByRole("menuitemradio");
    expect(sort.map((r) => [r.textContent, r.getAttribute("aria-checked")])).toEqual([
      ["Custom · drag to reorder", "true"],
      ["Newest first", "false"],
      ["Last activity", "false"],
      ["Name", "false"],
    ]);
    // Focus starts on the checked grouping, for the arrow keys.
    expect(document.activeElement).toBe(group[0]);

    fireEvent.click(sort[1]!);
    expect(onSortChange).toHaveBeenCalledWith("newest");
    expect(screen.queryByRole("menu")).toBeNull();
    fireEvent.click(within(openMenu()).getByText("Groups"));
    expect(onGroupByChange).toHaveBeenCalledWith("group");
  });

  it("keeps the list's heading as Sessions under either grouping", () => {
    for (const groupBy of ["project", "group"] as const) {
      renderSidebar([ws("a")], { groupBy });
      expect(screen.getByTestId("sidebar-axis-heading").textContent).toBe("Sessions");
      cleanup();
    }
  });

  it.each<[string, Partial<Props>, string, boolean]>([
    ["read-only", { readOnly: true }, "This Daemon is read-only.", false],
    ["CityHall", { canArrangeView: false }, "Managed by CityHall.", true],
  ])("shows a viewer who cannot change the view the current choice and why: %s", (_, over, reason, canCreate) => {
    const onGroupByChange = vi.fn();
    renderSidebar([ws("a")], { ...over, groupBy: "project", onGroupByChange });
    const menu = openMenu();
    expect(menu.getAttribute("aria-describedby")).toBe(within(menu).getByText(reason).id);
    const radios = within(menu).getAllByRole("menuitemradio");
    for (const item of radios) expect(item.getAttribute("aria-disabled")).toBe("true");
    expect(radios.find((r) => r.getAttribute("aria-checked") === "true")?.textContent).toBe("Repository");
    fireEvent.click(within(menu).getByText("Groups"));
    expect(onGroupByChange).not.toHaveBeenCalled();
    const newGroup = within(menu).getByRole("menuitem", { name: "+ New group…" });
    // A read-only Daemon keeps it reachable, described by the reason, as the choices are.
    expect([(newGroup as HTMLButtonElement).disabled, newGroup.getAttribute("aria-disabled")]).toEqual([
      false,
      canCreate ? null : "true",
    ]);
    fireEvent.click(newGroup);
    expect(!!screen.queryByRole("dialog", { name: "New group" })).toBe(canCreate);
  });

  it.each(["project", "group"] as const)("ends the Group by list with New group under %s", (groupBy) => {
    renderSidebar([ws("a")], { groupBy });
    const items = Array.from(openMenu().querySelectorAll("[role^=menuitem]"));
    expect(items.map((i) => i.textContent)[2]).toBe("+ New group…");
  });
});

describe("arranging in CityHall", () => {
  it.each<[Props["sort"], string | null]>([
    ["custom", "true"],
    ["name", null],
    ["newest", null],
  ])("leaves rows in place and lets Group headers move only under Custom: %s", (sort, draggable) => {
    renderSidebar([ws("a", { group_path: "team" }), ws("b", { group_path: "team" })], { canArrangeView: false, sort });
    expect(document.querySelectorAll("[aria-roledescription='Press and hold to reorder']")).toHaveLength(0);
    const headers = screen.getAllByTestId("sidebar-group-header");
    expect(headers.map((h) => h.getAttribute("data-draggable"))).toEqual([draggable]);
  });
});

describe("the Repository grouping", () => {
  it("lists a Group named after its repository under the repo header, and nests other Groups", () => {
    const workspaces = [
      ws("loose"),
      ws("same", { group_path: "aoe", status: "Waiting" }),
      ws("other", { group_path: "team" }),
    ];
    const nestedGroups = buildNestedSidebarGroups(
      [
        {
          id: "/repo-a",
          repoPath: "/repo-a",
          displayName: "aoe",
          remoteOwner: null,
          remoteOwnerKey: null,
          workspaces,
          status: "idle",
          collapsed: false,
          registeredProjects: [],
        },
      ],
      {
        idleDecayWindowMs: 60_000,
        compareWorkspace: compareWorkspacesByCustomOrder(workspaces.map((w) => w.id)),
        isSubgroupCollapsed: () => false,
      },
    );
    renderSidebar(workspaces, { groupBy: "project", nestedGroups });
    const headers = () => screen.getAllByTestId("sidebar-group-header").map((h) => h.getAttribute("data-group-id"));
    expect(headers()).toEqual(["/repo-a", "team"]);
    expect(titles().map((t) => t.match(/loose|same|other/)?.[0])).toEqual(["loose", "same", "other"]);
    const subgroup = screen.getByTestId("sidebar-nested-subgroup");
    expect(within(subgroup).queryByText(/same/)).toBeNull();

    // Needs you keeps the flattened rows under the repo header.
    toggleFilter();
    const needsYou = screen.getByTestId("sidebar-filter-needs-you");
    fireEvent.click(needsYou);
    expect(titles().map((t) => t.match(/loose|same|other/)?.[0])).toEqual(["same"]);
    expect(headers()).toEqual(["/repo-a"]);

    // Only the repository's label holds "aoe", and it still matches the flattened rows.
    fireEvent.click(needsYou);
    fireEvent.change(screen.getByTestId("sidebar-filter-input"), { target: { value: "aoe" } });
    expect(titles().map((t) => t.match(/loose|same|other/)?.[0])).toEqual(["loose", "same", "other"]);
  });
});

it("nests a child Session under its parent, until a filter hides the parent", () => {
  const depths = () =>
    screen
      .getAllByTestId("sidebar-session-row")
      .map((r) => [r.textContent, r.closest("[data-depth]")?.getAttribute("data-depth") ?? "0"]);
  renderSidebar([ws("fix-tests", { parent_session_id: "s-lead" }), ws("other"), ws("lead")]);
  expect(depths()).toEqual([
    [expect.stringContaining("other"), "0"],
    [expect.stringContaining("lead"), "0"],
    [expect.stringContaining("fix-tests"), "1"],
  ]);
  toggleFilter();
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "fix-tests" } });
  expect(depths()).toEqual([[expect.stringContaining("fix-tests"), "0"]]);
});

describe("the Needs you filter", () => {
  it("shows only workspaces needing attention, under their headers, and hides the footer", () => {
    const team = { group_path: "team" };
    const workspaces = [
      ws("calm", team),
      ws("waiting", { status: "Waiting", ...team }),
      ws("broken", { status: "Error", ...team }),
      ws("archived", { status: "Waiting", archived_at: "2026-01-01T00:00:00Z", ...team }),
    ];
    renderSidebar(workspaces);
    expect(screen.getByTestId("sidebar-sunk-section")).toBeTruthy();
    toggleFilter();
    const needsYou = screen.getByTestId("sidebar-filter-needs-you");
    fireEvent.click(needsYou);
    expect(needsYou.getAttribute("aria-pressed")).toBe("true");
    expect(titles().map((t) => t.match(/waiting|broken|calm/)?.[0])).toEqual(["waiting", "broken"]);
    expect(screen.getAllByTestId("sidebar-group-header")).toHaveLength(1);
    expect(screen.queryByTestId("sidebar-sunk-section")).toBeNull();

    // Closing the filter clears it.
    toggleFilter();
    expect(titles()).toHaveLength(3);
  });

  it("says so when nothing needs you", () => {
    renderSidebar([ws("calm")]);
    toggleFilter();
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    expect(screen.getByText("No Sessions match")).toBeTruthy();
    expect(screen.getByText("Nothing is waiting for you.")).toBeTruthy();
  });
});

describe("the Filter menu", () => {
  const facet: PluginUiEntry[] = [
    {
      plugin_id: "acme",
      slot: "filter-facet",
      id: "by-lane",
      payload: { label: "Lane", column: "lane-col", options: [{ value: "a", label: "Lane A" }] },
    },
    { plugin_id: "acme", slot: "row-column", id: "lane-col", session_id: "s-alpha", payload: { filter_values: ["a"] } },
  ];
  const menuButton = () => screen.getByTestId("sidebar-filter-menu");
  const openFilterMenu = () => {
    fireEvent.click(menuButton());
    return screen.getByRole("dialog", { name: "Filter Sessions" });
  };
  const check = (testId: string) => fireEvent.click(screen.getByTestId(testId));
  const chips = () => screen.queryAllByTestId("sidebar-filter-chip").map((c) => c.getAttribute("aria-label"));
  const result = () => screen.getByTestId("sidebar-filter-result").textContent;
  const legends = (dialog: HTMLElement) => [...dialog.querySelectorAll("legend")].map((l) => l.textContent);
  const optionText = (testId: string) => screen.getByTestId(testId).closest("label")?.textContent;

  it("counts the facet options once per change of entries or Sessions, not on every render", () => {
    plugin.entries = facet;
    const workspaces = [ws("alpha"), ws("beta", { status: "Running" })];
    const props = sidebarProps(workspaces, { sort: "custom" });
    const tree = (over: Partial<Props>) => (
      <SessionActionProvider
        sessions={workspaces.flatMap((w) => w.sessions)}
        runtimeEpoch="boot"
        observedById={{}}
        onSessionMutation={() => {}}
      >
        <WorkspaceSidebar {...props} {...over} />
      </SessionActionProvider>
    );
    const { rerender } = render(tree({}));
    const calls = () => tally.spy!.mock.calls.length;
    const before = calls();
    expect(before).toBeGreaterThan(0);
    rerender(tree({ sort: "name" }));
    expect(calls()).toBe(before);
    plugin.entries = [...facet];
    rerender(tree({ sort: "name" }));
    expect(calls()).toBeGreaterThan(before);
  });

  it("keeps a pick its plugin stops offering as a checkbox and a chip, so it never filters out of sight", () => {
    const lanes = (options: { value: string; label: string }[]): PluginUiEntry[] => [
      {
        plugin_id: "acme",
        slot: "filter-facet",
        id: "by-lane",
        payload: { label: "Lane", column: "lane-col", options },
      },
      {
        plugin_id: "acme",
        slot: "row-column",
        id: "lane-col",
        session_id: "s-alpha",
        payload: { filter_values: ["a"] },
      },
      {
        plugin_id: "acme",
        slot: "row-column",
        id: "lane-col",
        session_id: "s-beta",
        payload: { filter_values: ["b"] },
      },
    ];
    const workspaces = [ws("alpha"), ws("beta", { status: "Running" })];
    const props = sidebarProps(workspaces);
    const tree = () => (
      <SessionActionProvider
        sessions={workspaces.flatMap((w) => w.sessions)}
        runtimeEpoch="boot"
        observedById={{}}
        onSessionMutation={() => {}}
      >
        <WorkspaceSidebar {...props} />
      </SessionActionProvider>
    );
    plugin.entries = lanes([
      { value: "a", label: "Lane A" },
      { value: "b", label: "Lane B" },
    ]);
    const { rerender } = render(tree());
    toggleFilter();
    openFilterMenu();
    check("sidebar-facet-option-by-lane-a");
    expect(titles()).toHaveLength(1);

    plugin.entries = lanes([{ value: "b", label: "Lane B" }]);
    rerender(tree());
    expect(optionText("sidebar-facet-option-by-lane-a")).toBe("a1 Sessions");
    expect(chips()).toEqual(["Remove filter: Lane a"]);
    expect(titles()).toHaveLength(1);

    // An unrelated pick adds its own chip and no hidden filter: Running and lane a together match nothing.
    check("sidebar-filter-option-status-Running");
    expect(chips()).toEqual(["Remove filter: Running", "Remove filter: Lane a"]);
    expect(titles()).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Remove filter: Lane a" }));
    expect(screen.queryByTestId("sidebar-facet-option-by-lane-a")).toBeNull();
    expect(titles()).toHaveLength(1);
  });

  it("hands focus to the next checkbox when unchecking a pick removes its own, and Escape still closes", () => {
    const tree = (waiting: SessionResponse["status"]) => {
      const workspaces = [ws("alpha", { status: waiting }), ws("beta")];
      return (
        <SessionActionProvider
          sessions={workspaces.flatMap((w) => w.sessions)}
          runtimeEpoch="boot"
          observedById={{}}
          onSessionMutation={() => {}}
        >
          <WorkspaceSidebar {...sidebarProps(workspaces)} />
        </SessionActionProvider>
      );
    };
    const { rerender } = render(tree("Waiting"));
    toggleFilter();
    openFilterMenu();
    check("sidebar-filter-option-status-Waiting");
    rerender(tree("Running"));
    const waiting = screen.getByTestId("sidebar-filter-option-status-Waiting");
    waiting.focus();
    fireEvent.click(waiting);
    expect(waiting.isConnected).toBe(false);
    // Waiting is the first Status, so focus goes on to Running.
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-filter-option-status-Running"));
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Filter Sessions" })).toBeNull();
    expect(document.activeElement).toBe(menuButton());
  });

  it("lists only the Statuses, Agents and Projects in use, with their Session counts, and plugin facets", () => {
    plugin.entries = facet;
    renderSidebar([ws("alpha"), ws("beta", { status: "Running" }), ws("gamma", { status: "Running", tool: "codex" })]);
    toggleFilter();
    const dialog = openFilterMenu();
    expect(legends(dialog)).toEqual(["Status", "Agent", "Project", "Lane"]);
    expect(optionText("sidebar-filter-option-status-Running")).toMatch(/Running2 Sessions$/);
    expect(optionText("sidebar-filter-option-status-Idle")).toMatch(/Idle1 Sessions$/);
    expect(screen.queryByTestId("sidebar-filter-option-status-Error")).toBeNull();
    expect(optionText("sidebar-filter-option-agent-codex")).toBe("codex1 Sessions");
    expect(optionText("sidebar-facet-option-by-lane-a")).toBe("Lane A1 Sessions");
    // The facets live here now, not in the View menu.
    fireEvent.click(toggle());
    expect(screen.queryByTestId("sidebar-facet-toggle")).toBeNull();
  });

  it("names a registered Project as the registry does, and says when a path isn't one", () => {
    const loose = makeWorkspace("beta", [makeSession({ id: "s-beta", project_path: "/repos/loose" })], {
      projectPath: "/repos/loose",
    });
    renderSidebar([ws("alpha"), loose], {
      projects: [{ name: "Alpha app", path: "/repo-a/", scope: "global", pinned: false }],
    });
    toggleFilter();
    openFilterMenu();
    expect(optionText("sidebar-filter-option-project-/repo-a")).toBe("Alpha app1 Sessions");
    expect(optionText("sidebar-filter-option-project-/repos/loose")).toBe("loosenot a registered Project1 Sessions");
  });

  it("names the parent folder on the chips of two Projects that share a name", () => {
    const at = (id: string, path: string) =>
      makeWorkspace(id, [makeSession({ id: `s-${id}`, title: id, project_path: path, group_path: "" })], {
        projectPath: path,
      });
    renderSidebar([at("one", "/work/a/api"), at("two", "/work/b/api")]);
    toggleFilter();
    openFilterMenu();
    check("sidebar-filter-option-project-/work/a/api");
    check("sidebar-filter-option-project-/work/b/api");
    expect(chips()).toEqual(["Remove filter: api (a)", "Remove filter: api (b)"]);
    expect(screen.getAllByTestId("sidebar-filter-chip").map((c) => c.textContent)).toEqual(["api (a)", "api (b)"]);
  });

  it("shows each pick as a chip and counts what passes; removing a chip hands focus on", () => {
    renderSidebar([ws("alpha"), ws("beta", { status: "Running" }), ws("gamma", { status: "Running", tool: "codex" })]);
    toggleFilter();
    openFilterMenu();
    check("sidebar-filter-option-status-Running");
    check("sidebar-filter-option-agent-codex");
    expect(menuButton().getAttribute("aria-label")).toBe("Filter, 2 active");
    expect(chips()).toEqual(["Remove filter: Running", "Remove filter: codex"]);
    expect(titles()).toHaveLength(1);
    expect(result()).toBe("1 of 3 Sessions");
    fireEvent.click(screen.getByRole("button", { name: "Remove filter: Running" }));
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Remove filter: codex" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove filter: codex" }));
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-filter-needs-you"));
    expect(menuButton().getAttribute("aria-label")).toBe("Filter");
    expect(titles()).toHaveLength(3);
  });

  it("clears every pick, facet and Needs you when the bar closes, so nothing stays hidden out of sight", () => {
    plugin.entries = facet;
    renderSidebar([ws("alpha"), ws("beta", { status: "Running" })]);
    toggleFilter();
    openFilterMenu();
    check("sidebar-filter-option-status-Idle");
    check("sidebar-facet-option-by-lane-a");
    expect(titles()).toHaveLength(1);
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    toggleFilter();
    expect(titles()).toHaveLength(2);
    toggleFilter();
    expect(screen.getByTestId("sidebar-filter-needs-you").getAttribute("aria-pressed")).toBe("false");
    expect(chips()).toEqual([]);
    expect(menuButton().getAttribute("aria-label")).toBe("Filter");
    expect(screen.queryByTestId("sidebar-filter-result")).toBeNull();
  });

  it("clears picks and facets with Clear all, and focuses the field", () => {
    plugin.entries = facet;
    renderSidebar([ws("alpha"), ws("beta", { status: "Running" })]);
    toggleFilter();
    openFilterMenu();
    check("sidebar-filter-option-status-Idle");
    check("sidebar-facet-option-by-lane-a");
    fireEvent.click(screen.getByTestId("sidebar-filter-clear-all"));
    expect(titles()).toHaveLength(2);
    expect(chips()).toEqual([]);
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-filter-input"));
  });

  it("closes on Escape, back to its button, and leaves the bar and the app's Escape alone", () => {
    const onEscape = vi.fn();
    renderHook(() => useKeyboardShortcuts(() => ({ onEscape }) as unknown as ShortcutActions));
    renderSidebar([ws("alpha")]);
    toggleFilter();
    const dialog = openFilterMenu();
    expect(document.activeElement).toBe(dialog.querySelector("input"));
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Filter Sessions" })).toBeNull();
    expect(document.activeElement).toBe(menuButton());
    expect(screen.getByTestId("sidebar-filter-input")).toBeTruthy();
    expect(onEscape).not.toHaveBeenCalled();
  });
});

describe("the filter bar", () => {
  const input = () => screen.getByTestId("sidebar-filter-input") as HTMLInputElement;
  const type = (value: string) => fireEvent.change(input(), { target: { value } });
  const result = () => screen.getByTestId("sidebar-filter-result").textContent;
  /** One workspace whose Sessions have these statuses, each in the Group of the same index (none by default). */
  const multi = (id: string, statuses: SessionResponse["status"][], groupPaths: string[] = []) =>
    makeWorkspace(
      id,
      statuses.map((status, i) =>
        makeSession({
          id: `s-${id}-${i}`,
          title: `${id}-${i}`,
          project_path: "/repo-a",
          group_path: groupPaths[i] ?? "",
          status,
        }),
      ),
      { projectPath: "/repo-a" },
    );
  const deployTools: RepoGroup = {
    id: "/repos/deploy-tools",
    repoPath: "/repos/deploy-tools",
    displayName: "deploy-tools",
    remoteOwner: null,
    remoteOwnerKey: null,
    workspaces: [],
    status: "idle",
    collapsed: false,
    registeredProjects: [{ name: "deploy-tools", path: "/repos/deploy-tools", scope: "global" }],
  };
  const webTools: RepoGroup = {
    ...deployTools,
    id: "/repos/web-tools",
    repoPath: "/repos/web-tools",
    displayName: "web-tools",
    registeredProjects: [{ name: "web-tools", path: "/repos/web-tools", scope: "global" }],
  };

  it("says how many Sessions show, and Clear all brings back the full list", () => {
    renderSidebar([ws("alpha"), ws("beta"), ws("gamma", { status: "Waiting" })]);
    toggleFilter();
    expect(screen.queryByTestId("sidebar-filter-result")).toBeNull();
    type("alpha");
    // dnd-kit keeps its own status live region, so the line is found by id and checked for its role.
    expect(screen.getByTestId("sidebar-filter-result").getAttribute("role")).toBe("status");
    expect(result()).toBe("1 of 3 Sessions");
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    expect(result()).toBe("0 of 3 Sessions");
    fireEvent.click(screen.getByTestId("sidebar-filter-clear-all"));
    // The pressed button is gone, so focus goes to the field.
    expect(document.activeElement).toBe(input());
    expect(input().value).toBe("");
    expect(screen.getByTestId("sidebar-filter-needs-you").getAttribute("aria-pressed")).toBe("false");
    expect(titles()).toHaveLength(3);
    expect(screen.queryByTestId("sidebar-filter-result")).toBeNull();
  });

  it("names the filters when nothing matches, and Clear filters restores the list", () => {
    renderSidebar([ws("alpha"), ws("beta")], { savedProjects: [webTools] });
    toggleFilter();
    type("deploy");
    expect(titles()).toHaveLength(0);
    expect(screen.getByText("No Sessions match")).toBeTruthy();
    expect(screen.getByText("Nothing matches \u201cdeploy\u201d.")).toBeTruthy();
    expect(screen.queryByTestId("sidebar-projects-section")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));
    expect(document.activeElement).toBe(input());
    expect(titles()).toHaveLength(2);
    expect(screen.getByTestId("sidebar-projects-section")).toBeTruthy();
  });

  it("leaves the Projects section out while the filter shows Sessions but no Project", () => {
    renderSidebar([ws("alpha"), ws("beta")], { savedProjects: [webTools] });
    toggleFilter();
    type("alpha");
    expect(titles()).toHaveLength(1);
    expect(screen.queryByTestId("sidebar-projects-section")).toBeNull();
    fireEvent.click(screen.getByTestId("sidebar-filter-clear-all"));
    expect(screen.getByTestId("sidebar-projects-section")).toBeTruthy();
  });

  it("keeps a Project the text matches, with no empty state", () => {
    renderSidebar([ws("alpha")], { savedProjects: [deployTools] });
    toggleFilter();
    type("deploy");
    expect(screen.queryByTestId("sidebar-filter-empty")).toBeNull();
    expect(within(screen.getByTestId("sidebar-projects-section")).getByText("deploy-tools")).toBeTruthy();
  });

  it("shows the empty state in CityHall, where a matching Project has no section to show in", () => {
    renderSidebar([ws("alpha")], { savedProjects: [deployTools], canManageProjects: false });
    toggleFilter();
    type("deploy");
    expect(screen.getByTestId("sidebar-filter-empty")).toBeTruthy();
    expect(screen.queryByTestId("sidebar-projects-section")).toBeNull();
  });

  // A filter opens every header, and an open header shows no count, so only the line counts here.
  it("counts Sessions, not rows, in the line: a row of two, and a workspace split across Groups", () => {
    renderSidebar([multi("twin", ["Waiting", "Waiting"]), ws("beta")]);
    toggleFilter();
    expect(screen.getByTestId("sidebar-filter-needs-you-count").textContent).toBe("2");
    type("twin");
    expect(result()).toBe("2 of 3 Sessions");
    cleanup();
    renderSidebar([multi("split", ["Idle", "Idle", "Idle"], ["a", "a", "b"]), ws("beta")]);
    toggleFilter();
    type("split");
    expect(result()).toBe("3 of 4 Sessions");
  });

  it("with Needs you on, the line counts only the Sessions that need you, as the chip does", () => {
    renderSidebar([multi("mix", ["Waiting", "Idle"]), ws("beta")]);
    toggleFilter();
    type("mix");
    expect(result()).toBe("2 of 3 Sessions");
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    expect(result()).toBe("1 of 3 Sessions");
    expect(screen.getByTestId("sidebar-filter-needs-you-count").textContent).toBe("1");
  });

  it("with a Status picked, the line counts only the Sessions of that Status", () => {
    renderSidebar([multi("mix", ["Running", "Idle"]), ws("beta")]);
    toggleFilter();
    fireEvent.click(screen.getByTestId("sidebar-filter-menu"));
    fireEvent.click(screen.getByTestId("sidebar-filter-option-status-Running"));
    expect(result()).toBe("1 of 3 Sessions");
  });

  it("counts the Sessions an expanded row lists, an archived sibling included, and no footer row", () => {
    const archivedAt = "2026-01-01T00:00:00Z";
    const mix = makeWorkspace(
      "mix",
      [
        makeSession({ id: "s-mix-0", title: "mix-0", project_path: "/repo-a", group_path: "" }),
        makeSession({
          id: "s-mix-1",
          title: "mix-1",
          project_path: "/repo-a",
          group_path: "",
          archived_at: archivedAt,
        }),
      ],
      { projectPath: "/repo-a" },
    );
    renderSidebar([mix, ws("gone", { archived_at: archivedAt })]);
    toggleFilter();
    type("mix");
    fireEvent.click(screen.getByTestId("sidebar-group-expand-toggle"));
    const children = within(screen.getByTestId("sidebar-expanded-sessions")).getAllByTestId("sidebar-session-row");
    expect(children).toHaveLength(2);
    expect(result()).toBe("2 of 2 Sessions");
  });

  it("counts Needs you over every Session, whatever the text hides", () => {
    renderSidebar([ws("calm"), ws("waiting", { status: "Waiting" }), ws("broken", { status: "Error" })]);
    toggleFilter();
    const count = () => screen.getByTestId("sidebar-filter-needs-you-count").textContent;
    expect(count()).toBe("2");
    type("calm");
    expect(count()).toBe("2");
  });

  it("gives a header the count and pill of the rows it shows, the count only while collapsed", () => {
    for (const collapsed of [false, true]) {
      const workspaces = [
        ws("calm", { group_path: "team" }),
        ws("waiting", { status: "Waiting", group_path: "team" }),
        ws("broken", { status: "Error", group_path: "team" }),
      ];
      const groups = buildSessionGroups(workspaces, {
        idleDecayWindowMs: 60_000,
        compareWorkspace: compareWorkspacesByCustomOrder(workspaces.map((w) => w.id)),
        isCollapsed: () => collapsed,
      });
      renderSidebar(workspaces, { groups });
      const header = () => screen.getAllByTestId("sidebar-group-header")[0]!;
      const count = () => within(header()).queryByTestId("sidebar-group-session-count")?.textContent;
      expect(titles()).toHaveLength(collapsed ? 0 : 3);
      expect(count()).toBe(collapsed ? "(3)" : undefined);
      expect(within(header()).queryByTestId("sidebar-group-waiting-badge")).not.toBeNull();
      expect(within(header()).queryByTestId("sidebar-group-attention-badge")).not.toBeNull();
      toggleFilter();
      type("calm");
      // A filter opens every header, so none counts.
      expect(count()).toBeUndefined();
      expect(within(header()).queryByTestId("sidebar-group-waiting-badge")).toBeNull();
      expect(within(header()).queryByTestId("sidebar-group-attention-badge")).toBeNull();
      cleanup();
    }
  });

  it("clears the text on the first Escape and hides the bar on the next, keeping the app's Escape out", () => {
    const onEscape = vi.fn();
    renderHook(() => useKeyboardShortcuts(() => ({ onEscape }) as unknown as ShortcutActions));
    renderSidebar([ws("alpha"), ws("beta")]);
    toggleFilter();
    type("alpha");
    fireEvent.keyDown(input(), { key: "Escape" });
    expect(input().value).toBe("");
    expect(titles()).toHaveLength(2);
    fireEvent.keyDown(input(), { key: "Escape" });
    expect(screen.queryByTestId("sidebar-filter-input")).toBeNull();
    expect(onEscape).not.toHaveBeenCalled();
  });

  it("clears only the text from its clear button, keeping focus in the field", () => {
    renderSidebar([ws("alpha"), ws("beta")]);
    toggleFilter();
    type("alpha");
    fireEvent.click(screen.getByRole("button", { name: "Clear text" }));
    expect(input().value).toBe("");
    expect(document.activeElement).toBe(input());
    expect(screen.queryByRole("button", { name: "Clear text" })).toBeNull();
  });
});

describe("the Groups grouping", () => {
  it("lists a lone Ungrouped's sessions without its header, which returns beside another Group", () => {
    renderSidebar([ws("alpha"), ws("beta")]);
    expect(titles()).toHaveLength(2);
    expect(screen.queryByTestId("sidebar-group-header")).toBeNull();
    cleanup();

    renderSidebar([ws("alpha"), ws("beta", { group_path: "team" })]);
    expect(screen.getAllByTestId("sidebar-group-header").map((h) => h.textContent)).toEqual([
      expect.stringContaining("Ungrouped"),
      expect.stringContaining("team"),
    ]);
  });
});
