// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { SessionResponse, Workspace } from "../../lib/types";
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
});

describe("the sidebar view button", () => {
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
  const optionText = (testId: string) => screen.getByTestId(testId).closest("label")?.textContent;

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
});
