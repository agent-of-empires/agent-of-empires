// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import { buildNestedSidebarGroups, buildSessionGroups } from "../../lib/sidebarGroups";
import { compareWorkspacesByCustomOrder } from "../../lib/sidebarSort";
import type { RepoGroup, SessionResponse, Workspace } from "../../lib/types";
import type { PluginUiEntry } from "../../lib/api";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

const plugin = vi.hoisted(() => ({ entries: [] as PluginUiEntry[] }));
vi.mock("../../lib/pluginUiContext", async (importActual) => ({
  ...(await importActual<typeof import("../../lib/pluginUiContext")>()),
  usePluginUiEntries: () => plugin.entries,
}));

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
  return screen.getByRole("menu", { name: "View options" });
};
/** The filter row opens from the View options menu. */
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

  it("offers both groupings and the three sorts as radios and reports a pick", () => {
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

  it("counts Sessions, not rows: a row of two, and a workspace split across Groups", () => {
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

  it("with Needs you on, counts only the Sessions that need you, as the chip does", () => {
    renderSidebar([multi("mix", ["Waiting", "Idle"]), ws("beta")]);
    toggleFilter();
    type("mix");
    expect(result()).toBe("2 of 3 Sessions");
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    expect(result()).toBe("1 of 3 Sessions");
    expect(screen.getByTestId("sidebar-filter-needs-you-count").textContent).toBe("1");
  });

  it("clears a plugin facet with Clear all, and gives focus to the View button while the bar is closed", () => {
    plugin.entries = [
      {
        plugin_id: "acme",
        slot: "filter-facet",
        id: "by-status",
        payload: { label: "Status", column: "status-col", options: [{ value: "running" }] },
      },
      {
        plugin_id: "acme",
        slot: "row-column",
        id: "status-col",
        session_id: "s-alpha",
        payload: { filter_values: ["running"] },
      },
    ];
    renderSidebar([ws("alpha"), ws("beta")]);
    fireEvent.click(toggle());
    fireEvent.click(screen.getByTestId("sidebar-facet-toggle"));
    fireEvent.click(screen.getByTestId("sidebar-facet-option-by-status-running"));
    expect(titles()).toHaveLength(1);
    fireEvent.click(screen.getByTestId("sidebar-filter-clear-all"));
    expect(titles()).toHaveLength(2);
    expect(screen.queryByTestId("sidebar-filter-result")).toBeNull();
    expect(document.activeElement).toBe(toggle());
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
      const workspaces = [ws("calm", { group_path: "team" }), ws("waiting", { status: "Waiting", group_path: "team" })];
      const groups = buildSessionGroups(workspaces, {
        idleDecayWindowMs: 60_000,
        compareWorkspace: compareWorkspacesByCustomOrder(workspaces.map((w) => w.id)),
        isCollapsed: () => collapsed,
      });
      renderSidebar(workspaces, { groups });
      const header = () => screen.getAllByTestId("sidebar-group-header")[0]!;
      const count = () => within(header()).queryByTestId("sidebar-group-session-count")?.textContent;
      expect(titles()).toHaveLength(collapsed ? 0 : 2);
      expect(count()).toBe(collapsed ? "(2)" : undefined);
      expect(within(header()).queryByTestId("sidebar-group-attention-badge")).not.toBeNull();
      toggleFilter();
      type("calm");
      // A filter opens every header, so none counts.
      expect(count()).toBeUndefined();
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
