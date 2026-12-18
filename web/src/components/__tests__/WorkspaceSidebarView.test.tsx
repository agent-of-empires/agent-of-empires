// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { SessionResponse, Workspace } from "../../lib/types";
import { makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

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

let fetchSpy: ReturnType<typeof stubFetch>;
beforeEach(() => {
  window.localStorage.clear();
  fetchSpy = stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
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

describe("the Hidden section", () => {
  const PAST = "2026-01-01T00:00:00Z";
  const setGroupHidden = (header: HTMLElement) => {
    fireEvent.contextMenu(header);
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-hide"));
  };
  const hideRequests = () =>
    fetchSpy.mock.calls
      .filter(([url]) => url === "/api/groups/hide")
      .map(([, init]) => JSON.parse(init!.body as string));

  it("folds hidden rows above the footer with their waiting count, and a filter opens it", () => {
    const old = { group_path: "old", hidden: true, hidden_group: "old" };
    const { onCreateSession } = renderSidebar(
      [
        ws("kept"),
        ws("quiet", { hidden: true, hidden_at: PAST }),
        ws("asks", { status: "Waiting", ...old }),
        ws("done", { hidden: true, hidden_at: PAST, archived_at: PAST }),
      ],
      { hiddenGroups: { default: ["old"] }, onCreateSession: vi.fn() },
    );
    const section = screen.getByTestId("sidebar-hidden-section");
    const toggle = screen.getByTestId("sidebar-hidden-toggle");
    expect(titles().map((t) => t.match(/kept|quiet|asks|done/)?.[0])).toEqual(["kept"]);
    expect(toggle.textContent).toContain("Hidden (2)");
    expect(screen.getByTestId("sidebar-hidden-waiting").textContent).toBe("· 1 waiting");
    const sunk = screen.getByTestId("sidebar-sunk-section");
    expect(section.compareDocumentPosition(sunk) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Needs you lists the waiting hidden row, under its Group's header in the section.
    toggleFilter();
    fireEvent.click(screen.getByTestId("sidebar-filter-needs-you"));
    expect(
      within(section)
        .getAllByTestId("sidebar-session-row")
        .map((r) => r.textContent),
    ).toEqual([expect.stringContaining("asks")]);
    expect(within(section).getByTestId("sidebar-group-header").textContent).toContain("old");
    toggleFilter();

    fireEvent.click(toggle);
    expect(
      within(section)
        .getAllByTestId("sidebar-session-row")
        .map((r) => r.textContent),
    ).toEqual([expect.stringContaining("asks"), expect.stringContaining("quiet")]);

    // A hidden row keeps the ordinary row's project action, under a Group and on its own.
    for (const row of within(section).getAllByTestId("sidebar-session-row")) {
      fireEvent.contextMenu(row);
      fireEvent.click(screen.getByTestId("sidebar-context-menu-new-session"));
    }
    expect(vi.mocked(onCreateSession).mock.calls).toEqual([["/repo-a"], ["/repo-a"]]);
  });

  it("unhides each Group only in the profiles that hide it, also once its last live row is archived", () => {
    // One worktree row of two profiles, each hiding another Group above it.
    const shared = makeWorkspace("shared", [
      makeSession({ id: "p1", profile: "one", group_path: "a/b", hidden: true, hidden_group: "a" }),
      makeSession({ id: "p2", profile: "two", group_path: "a/b", hidden: true, hidden_group: "a/b" }),
    ]);
    const archived = ws("gone", { group_path: "done", hidden_group: "done", archived_at: PAST });
    renderSidebar([shared, archived], { hiddenGroups: { default: ["done"], one: ["a"], two: ["a/b"] } });
    fireEvent.click(screen.getByTestId("sidebar-hidden-toggle"));
    const headers = within(screen.getByTestId("sidebar-hidden-section")).getAllByTestId("sidebar-group-header");
    expect(headers).toHaveLength(3);
    headers.forEach(setGroupHidden);
    expect(hideRequests()).toEqual([
      { group: { profile: "one", path: "a" }, hidden: false },
      { group: { profile: "two", path: "a/b" }, hidden: false },
      { group: { profile: "default", path: "done" }, hidden: false },
    ]);
  });

  it("hides a Group only in the profiles where no other Group hides it yet", () => {
    renderSidebar(
      [
        ws("shown", { profile: "one", group_path: "a/b" }),
        ws("covered", { profile: "two", group_path: "a/b", hidden: true, hidden_group: "a" }),
      ],
      { hiddenGroups: { two: ["a"] } },
    );
    setGroupHidden(screen.getAllByTestId("sidebar-group-header")[0]!);
    expect(hideRequests()).toEqual([{ group: { profile: "one", path: "a/b" }, hidden: true }]);
  });
});
