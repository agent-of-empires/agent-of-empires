// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";

import { WorkspaceSidebar } from "../WorkspaceSidebar";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { SessionResponse, Workspace } from "../../lib/types";
import { buildNestedSidebarGroups } from "../../lib/sidebarGroups";
import { toastBus } from "../../lib/toastBus";
import { jsonResponse, makeSession, makeWorkspace, sidebarProps, stubFetch } from "./fixtures";

type Props = React.ComponentProps<typeof WorkspaceSidebar>;

const ws = (id: string, over: Partial<SessionResponse> = {}): Workspace =>
  makeWorkspace(id, [makeSession({ id: `s-${id}`, title: id, project_path: "/repo-a", group_path: "", ...over })], {
    projectPath: "/repo-a",
  });

// What the Daemon lists in every state, read at the start of a rename: by default the Sessions last rendered.
let listed: SessionResponse[] = [];
const LISTED = { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "2" };
const listing = (sessions: SessionResponse[]) =>
  Response.json({ sessions, workspace_ordering: [] }, { headers: LISTED });

function sidebar(workspaces: Workspace[], props: Props) {
  listed = workspaces.flatMap((w) => w.sessions);
  return (
    <SessionActionProvider sessions={listed} runtimeEpoch="boot" observedById={{}} onSessionMutation={() => {}}>
      <WorkspaceSidebar {...props} />
    </SessionActionProvider>
  );
}

function renderSidebar(workspaces: Workspace[], over: Partial<Props> = {}) {
  const props = sidebarProps(workspaces, over);
  render(sidebar(workspaces, props));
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
  const answer = fetchSpy.getMockImplementation()!;
  fetchSpy.mockImplementation(async (url, init) => {
    if (String(url) === "/api/sessions?state=all") return listing(listed);
    if (String(url) !== "/api/groups" || init?.method !== "PATCH") return answer(url, init);
    // The Daemon moves what is stored at the path or under it, spelled as sent.
    const { source, target } = JSON.parse(init.body as string);
    const under = (path: string) => path === source.path || path.startsWith(`${source.path}/`);
    listed = listed.map((s) =>
      s.profile === source.profile && under(s.group_path ?? "")
        ? { ...s, group_path: `${target.path}${(s.group_path ?? "").slice(source.path.length)}` }
        : s,
    );
    return new Response(null, { status: 204 });
  });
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

it("archives the unused Sessions in one click, then offers to do it automatically", async () => {
  const infoAction = vi.fn();
  toastBus.handler = { push: vi.fn(), error: vi.fn(), info: vi.fn(), openLink: vi.fn(), action: vi.fn(), infoAction };
  onTestFinished(() => void (toastBus.handler = null));
  const ids = ["s-old", "s-older"];
  fetchSpy.mockImplementation(async () => jsonResponse({ archived: ids, failed: [], automatic: false }));
  const unused = { unused_since: "2026-01-01T00:00:00Z" };
  const { onRefresh } = renderSidebar([ws("old", unused), ws("current"), ws("older", unused)], { onRefresh: vi.fn() });
  expect(titles().map((t) => t.includes("unused"))).toEqual([true, false, true]);

  fireEvent.click(within(screen.getByRole("group", { name: "Unused Sessions" })).getByText("Archive all"));
  await waitFor(() => expect(onRefresh).toHaveBeenCalled());
  const [, , accept] = infoAction.mock.calls[0]!;
  accept();
  const changes = fetchSpy.mock.calls.filter(([, init]) => init?.body);
  expect(changes.map(([url, init]) => [url, JSON.parse(init!.body as string)])).toEqual([
    ["/api/sessions/archive-unused", { ids }],
    ["/api/settings", { session: { unused_sessions: "mark_and_archive" } }],
  ]);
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
  /** Focus is shown, as after a key press; jsdom can't tell. The browser tests cover keyboard and mouse. */
  const showFocus = () => {
    const query = Element.prototype.querySelector;
    const spy = vi.spyOn(Element.prototype, "querySelector");
    spy.mockImplementation(function (this: Element, selector: string) {
      return query.call(this, selector === ":focus-visible" ? ":focus" : selector);
    });
    onTestFinished(() => spy.mockRestore());
  };
  const hideRequests = () =>
    fetchSpy.mock.calls
      .filter(([url]) => url === "/api/groups/hide")
      .map(([, init]) => JSON.parse(init!.body as string));

  it("folds hidden rows above the footer, counting none that need you, and a filter opens it", () => {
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
    const section = () => screen.getByTestId("sidebar-hidden-section");
    const toggle = () => screen.getByTestId("sidebar-hidden-toggle");
    expect(titles().map((t) => t.match(/kept|quiet|asks|done/)?.[0])).toEqual(["kept"]);
    expect(toggle().textContent).toContain("Hidden (2)");
    expect(within(section()).queryAllByText(/waiting/)).toEqual([]);
    const sunk = screen.getByTestId("sidebar-sunk-section");
    expect(section().compareDocumentPosition(sunk) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Needs you leaves the waiting hidden row out; a query lists it under its Group's header in the section.
    toggleFilter();
    const needsYou = screen.getByTestId("sidebar-filter-needs-you");
    fireEvent.click(needsYou);
    expect(screen.getByTestId("sidebar-filter-needs-you-count").textContent).toBe("0");
    expect(titles()).toEqual([]);
    fireEvent.click(needsYou);
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "asks" } });
    expect(
      within(section())
        .getAllByTestId("sidebar-session-row")
        .map((r) => r.textContent),
    ).toEqual([expect.stringContaining("asks")]);
    expect(within(section()).getByTestId("sidebar-group-header").textContent).toContain("old");
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "" } });
    toggleFilter();

    fireEvent.click(toggle());
    expect(within(section()).queryByTestId("sidebar-group-needs-you-badge")).toBeNull();
    expect(
      within(section())
        .getAllByTestId("sidebar-session-row")
        .map((r) => r.textContent),
    ).toEqual([expect.stringContaining("asks"), expect.stringContaining("quiet")]);

    // A hidden row keeps the ordinary row's project action, under a Group and on its own.
    for (const row of within(section()).getAllByTestId("sidebar-session-row")) {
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

  /** Session ids sent to archive, after "Archive all" in `header`'s menu. */
  const archiveAll = async (header: HTMLElement) => {
    fireEvent.contextMenu(header);
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-archive-all"));
    await waitFor(() => expect(archived().length).toBeGreaterThan(0));
    await act(async () => {});
    return archived();
  };
  const archived = () =>
    fetchSpy.mock.calls.map(([url]) => String(url).match(/sessions\/(.+)\/archive$/)?.[1]).filter((id) => id != null);

  // One worktree: the first Session hidden on its own, two under another hidden Group each, and one visible.
  const mixed = () => {
    const under = { group_path: "a/b", hidden: true };
    return makeWorkspace(
      "mixed",
      [
        makeSession({ id: "alone", title: "alone", ...under, hidden_at: PAST }),
        makeSession({ id: "one", title: "one", profile: "one", ...under, hidden_group: "a" }),
        makeSession({ id: "two", title: "two", profile: "two", ...under, hidden_group: "a/b" }),
        makeSession({ id: "shown", title: "shown", group_path: "a/b" }),
      ],
      { projectPath: "/repo-a" },
    );
  };
  const mixedProps: Partial<Props> = { hiddenGroups: { one: ["a"], two: ["a/b"] } };
  const rowIds = (within_: HTMLElement) =>
    within(within_)
      .queryAllByTestId("sidebar-session-row")
      .map((r) => r.getAttribute("href")?.replace("/session/", ""));

  it("lists each Session of a shared worktree once: the visible one outside, the rest under what hides them", () => {
    renderSidebar([mixed()], mixedProps);
    const nav = screen.getByRole("navigation", { name: "Sessions sidebar" });
    expect(rowIds(nav)).toEqual(["shown"]);
    expect(screen.getByTestId("sidebar-hidden-toggle").textContent).toContain("Hidden (3)");

    fireEvent.click(screen.getByTestId("sidebar-hidden-toggle"));
    const section = screen.getByTestId("sidebar-hidden-section");
    expect(rowIds(section)).toEqual(["one", "two", "alone"]);
    const [a] = within(section).getAllByTestId("sidebar-group-header");
    fireEvent.click(within(a!).getByRole("button", { expanded: true }));
    expect(rowIds(section), "folding a").toEqual(["two", "alone"]);
  });

  it("lists a snoozed Session in the footer while the one its Group hides with it stays in Hidden", () => {
    const under = { group_path: "old", hidden: true, hidden_group: "old" };
    const shared = makeWorkspace("shared", [
      makeSession({ id: "live", title: "live", ...under }),
      makeSession({ id: "asleep", title: "asleep", ...under, snoozed_until: "2999-01-01T00:00:00Z" }),
    ]);
    renderSidebar([shared], { hiddenGroups: { default: ["old"] } });
    fireEvent.click(screen.getByTestId("sidebar-hidden-toggle"));
    fireEvent.click(screen.getByTestId("sidebar-sunk-toggle"));
    expect(rowIds(screen.getByTestId("sidebar-hidden-section"))).toEqual(["live"]);
    expect(rowIds(screen.getByTestId("sidebar-sunk-section"))).toEqual(["asleep"]);
  });

  it.each([
    ["a hidden Group", 1, "one"],
    ["a visible Group", 0, "shown"],
  ])("archives only the Sessions under %s", async (_name, at, expected) => {
    vi.stubGlobal("confirm", () => true);
    renderSidebar([mixed()], mixedProps);
    fireEvent.click(screen.getByTestId("sidebar-hidden-toggle"));
    expect(await archiveAll(screen.getAllByTestId("sidebar-group-header")[at]!)).toEqual([expected]);
  });

  it("archives only a Repository's visible Sessions from its header", async () => {
    vi.stubGlobal("confirm", () => true);
    const repo = { id: "/repo-a", repoPath: "/repo-a", displayName: "repo-a", remoteOwner: null, remoteOwnerKey: null };
    const nestedGroups = buildNestedSidebarGroups(
      [{ ...repo, workspaces: [mixed()], status: "idle", collapsed: false, registeredProjects: [] }],
      { idleDecayWindowMs: 60_000, compareWorkspace: () => 0, isSubgroupCollapsed: () => false },
    );
    renderSidebar([mixed()], { ...mixedProps, groupBy: "project", nestedGroups });
    expect(await archiveAll(screen.getAllByTestId("sidebar-group-header")[0]!)).toEqual(["shown"]);
  });

  it("moves focus to the Hidden toggle when the last visible Group is hidden from the keyboard", async () => {
    showFocus();
    const live = [ws("last", { group_path: "work" })];
    const { rerender } = render(sidebar(live, sidebarProps(live)));
    const header = within(screen.getByTestId("sidebar-group-header")).getByRole("button", { expanded: true });
    header.focus();
    fireEvent.keyDown(header, { key: "F10", shiftKey: true });
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-hide"));
    expect(document.activeElement).toBe(header);

    const gone = [ws("last", { group_path: "work", hidden: true, hidden_group: "work" })];
    rerender(sidebar(gone, sidebarProps(gone, { hiddenGroups: { default: ["work"] } })));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("sidebar-hidden-toggle")));
  });

  it("moves focus to Snoozed & archived, not Hidden, when Archive all takes the only visible Group", async () => {
    showFocus();
    vi.stubGlobal("confirm", () => true);
    const hidden = ws("other", { group_path: "old", hidden: true, hidden_group: "old" });
    const over = { hiddenGroups: { default: ["old"] } };
    const live = [ws("last", { group_path: "work" }), hidden];
    const { rerender } = render(sidebar(live, sidebarProps(live, over)));
    const header = within(screen.getByTestId("sidebar-group-header")).getByRole("button", { expanded: true });
    header.focus();
    fireEvent.keyDown(header, { key: "F10", shiftKey: true });
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-archive-all"));

    const sunk = [ws("last", { group_path: "work", archived_at: PAST }), hidden];
    rerender(sidebar(sunk, sidebarProps(sunk, over)));
    expect(screen.queryByTestId("sidebar-hidden-toggle")).not.toBeNull();
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("sidebar-sunk-toggle")));
  });

  it("leaves focus alone when a row is hidden with the mouse", async () => {
    const live = [ws("a", {}), ws("b", {})];
    const { rerender } = render(sidebar(live, sidebarProps(live)));
    const row = screen.getAllByTestId("sidebar-session-row")[0]!;
    fireEvent.contextMenu(row);
    fireEvent.click(screen.getByTestId("sidebar-context-menu-more"));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-hide"));
    const moved = [ws("a", { hidden: true, hidden_at: PAST }), ws("b", {})];
    rerender(sidebar(moved, sidebarProps(moved)));
    await act(async () => {});
    expect(row.isConnected).toBe(false);
    expect(document.activeElement).toBe(document.body);
  });

  it("moves focus to the restored header when the only Group, folded, is unhidden", async () => {
    showFocus();
    const hidden = [ws("last", { group_path: "work", hidden: true, hidden_group: "work" })];
    const { rerender } = render(sidebar(hidden, sidebarProps(hidden, { hiddenGroups: { default: ["work"] } })));
    fireEvent.click(screen.getByTestId("sidebar-hidden-toggle"));
    within(screen.getByTestId("sidebar-group-header")).getByRole("button", { expanded: true }).focus();
    setGroupHidden(screen.getByTestId("sidebar-group-header"));

    const back = [ws("last", { group_path: "work" })];
    const folded = sidebarProps(back);
    rerender(sidebar(back, { ...folded, groups: folded.groups.map((g) => ({ ...g, collapsed: true })) }));
    const header = within(screen.getByTestId("sidebar-group-header")).getByRole("button", { expanded: false });
    await waitFor(() => expect(document.activeElement).toBe(header));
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

describe("Rename group", () => {
  const header = (name: string) =>
    screen.getAllByTestId("sidebar-group-header").find((h) => h.textContent?.includes(name))!;
  const openRename = (name: string) => {
    fireEvent.contextMenu(header(name));
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-rename"));
    return screen.getByRole("textbox", { name: "Group name" }) as HTMLInputElement;
  };
  const renames = () =>
    fetchSpy.mock.calls
      .filter(([, init]) => init?.method === "PATCH")
      .map(([, init]) => JSON.parse(init!.body as string));
  const repo = { id: "/repo-a", repoPath: "/repo-a", displayName: "repo-a", remoteOwner: null, remoteOwnerKey: null };
  const byRepos = (lists: Workspace[][]) => ({
    groupBy: "project" as const,
    nestedGroups: buildNestedSidebarGroups(
      lists.map((workspaces, i) => {
        const id = `/repo-${"ab"[i]}`;
        const shown = { status: "idle" as const, collapsed: false, registeredProjects: [] };
        return { ...repo, ...shown, id, repoPath: id, displayName: id.slice(1), workspaces };
      }),
      { idleDecayWindowMs: 60_000, compareWorkspace: () => 0, isSubgroupCollapsed: () => false },
    ),
  });
  const byRepo = (workspaces: Workspace[]) => byRepos([workspaces]);
  const TWO = [ws("a", { group_path: "team" }), ws("b")];

  it.each<[string, Partial<Props>, string, boolean]>([
    ["a stored Group", {}, "team", true],
    ["Ungrouped", {}, "Ungrouped", false],
    ["a read-only Daemon", { readOnly: true }, "team", false],
    ["a Repository header", byRepo(TWO), "repo-a", false],
    ["a Group under a Repository", byRepo(TWO), "team", true],
  ])("offers Rename on %s", (_n, over, name, offered) => {
    renderSidebar(TWO, over);
    fireEvent.contextMenu(header(name));
    expect(!!screen.queryByTestId("sidebar-group-context-menu-rename")).toBe(offered);
  });

  it("renames a nested Group in each profile, keeping its parent; Escape sends nothing and refocuses", async () => {
    const onGroupRenamed = vi.fn();
    const workspaces = [ws("a", { group_path: "team/web", profile: "work" }), ws("b", { group_path: "team/web" })];
    renderSidebar(workspaces, { onGroupRenamed });
    let field = openRename("web");
    expect([field.value, field.selectionStart, field.selectionEnd]).toEqual(["web", 0, 3]);
    fireEvent.keyDown(field, { key: "Escape" });
    expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull();
    expect(document.activeElement).toBe(within(header("web")).getByRole("button", { expanded: true }));
    field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    // Each write names the Sessions it read, so the Daemon refuses it if they changed.
    expect(renames()).toEqual(
      [
        ["default", "s-b"],
        ["work", "s-a"],
      ].map(([profile, id]) => ({
        source: { profile, path: "team/web" },
        target: { profile, path: "team/app" },
        expected_session_ids: [id],
      })),
    );
    expect(onGroupRenamed).toHaveBeenCalledWith("team/web", "team/app", { keepOld: false, clearNew: true });
  });

  it.each([
    ["Groups", {}],
    ["Repositories", byRepo([ws("a", { group_path: "team" }), ws("b", { group_path: "team/child", profile: "work" })])],
  ])("renames a Group in every profile with a Session under it, in %s", async (_n, over) => {
    // Only work has team/child, and the team header shows default's Session alone.
    renderSidebar([ws("a", { group_path: "team" }), ws("b", { group_path: "team/child", profile: "work" })], over);
    const field = openRename("team");
    fireEvent.change(field, { target: { value: "crew" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(renames().map((r) => r.source.profile)).toEqual(["default", "work"]));
  });

  it("leaves Enter and Escape to an input method while it composes", () => {
    renderSidebar([ws("a", { group_path: "web" })]);
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    for (const key of ["Enter", "Escape"]) fireEvent.keyDown(field, { key, isComposing: true });
    expect(screen.getByRole("textbox", { name: "Group name" })).toBe(field);
    expect(renames()).toEqual([]);
  });

  it("keeps the field open on Escape while the first profile's rename is being written", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    let finish = (_: Response) => {};
    fetchSpy.mockImplementation(async (url, init) =>
      init?.method === "PATCH" ? new Promise<Response>((done) => (finish = done)) : answer(url, init),
    );
    renderSidebar(["default", "work"].map((profile) => ws(profile, { group_path: "web", profile })));
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(renames()).toHaveLength(1));
    expect(field.dataset.ownsEscape).toBe("open");
    fireEvent.keyDown(field, { key: "Escape" });
    expect(screen.getByRole("textbox", { name: "Group name" })).toBe(field);
    finish(new Response(null, { status: 409 }));
    expect((await screen.findByRole("alert")).textContent).toBe("The Daemon refused the rename without saying why.");
  });

  it("gives the header back when Rename is taken away mid-edit", () => {
    const workspaces = [ws("a", { group_path: "web" })];
    const { rerender } = render(sidebar(workspaces, sidebarProps(workspaces)));
    openRename("web");
    rerender(sidebar(workspaces, sidebarProps(workspaces, { readOnly: true })));
    expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull();
    expect(within(header("web")).getByRole("button", { expanded: true }).hidden).toBe(false);
  });

  const PART = "Renamed web to app in the default profile.";
  const UNSURE = "Couldn't confirm it in the mid profile";
  const LEFT = ", so the zed profile wasn't tried.";
  it.each<[string, number[], string | null, string | null, boolean?]>([
    ["a later profile refusing", [204, 409], "web", `${PART} The mid profile refused it${LEFT}`],
    ["a 500 after the move", [204, 500, 204], "app", null],
    // Trash loaded: only a read of every state lists it.
    ["a 500 after the move of a trashed Session", [204, 500, 204], "app", null, true],
    // The list may have been published before the write committed.
    ["a 500 with the old paths still listed", [204, 500], "web", `${PART} ${UNSURE}${LEFT}`],
    ["a 500 with the Sessions elsewhere", [204, 500], "other", `${PART} ${UNSURE}${LEFT}`],
    ["a 500 and no list in time", [204, 500], null, `${PART} ${UNSURE}${LEFT}`],
  ])("reports %s in the sidebar, by the Sessions' paths", async (_n, statuses, midNow, said, trashed) => {
    const deadline = new AbortController();
    const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
    onTestFinished(() => timeout.mockRestore());
    const answer = fetchSpy.getMockImplementation()!;
    const reads = () => fetchSpy.mock.calls.filter(([url]) => String(url).startsWith("/api/sessions?")).length;
    const stall = (signal?: AbortSignal | null) =>
      new Promise<Response>((_, reject) => signal?.addEventListener("abort", () => reject(new Error())));
    let n = 0;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") return new Response(null, { status: statuses[n++] });
      // The first read is the rename's inventory; the later ones read a lost write back.
      if (!String(url).startsWith("/api/sessions?") || reads() === 1) return answer(url, init);
      if (midNow === null && n >= 2) return stall(init?.signal);
      const paths: Record<string, string> = {
        default: n >= 1 ? "app" : "web",
        mid: n >= 2 ? (midNow ?? "web") : "web",
        zed: n >= 3 ? "app" : "web",
      };
      const gone = trashed ? { trashed_at: "2026-01-01T00:00:00Z" } : {};
      const now = Object.entries(paths).map(([p, g]) => ws(p, { group_path: g, profile: p, ...(p === "mid" && gone) }));
      const shown = (x: { trashed_at?: string | null }) => !x.trashed_at || String(url).includes("state=all");
      return listing(now.flatMap((w) => w.sessions).filter(shown));
    });
    renderSidebar(["default", "mid", "zed"].map((profile) => ws(profile, { group_path: "web", profile })));
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    if (midNow === null) {
      await waitFor(() => expect(reads()).toBe(3));
      deadline.abort();
    }
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    expect(screen.queryByTestId("sidebar-rename-notice")?.querySelector("p")?.textContent ?? null).toBe(said);
    expect(renames()).toHaveLength(statuses.length);
  });

  // Each profile's first write lands and its second is refused, so every rename here stops part-way.
  const partial = () => {
    const answer = fetchSpy.getMockImplementation()!;
    let patches = 0;
    fetchSpy.mockImplementation(async (url, init) =>
      init?.method === "PATCH" && patches++ % 2 ? new Response(null, { status: 409 }) : answer(url, init),
    );
  };
  const rename = async (name: string, to: string) => {
    const field = openRename(name);
    fireEvent.change(field, { target: { value: to } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
  };
  const notices = () => screen.queryAllByTestId("sidebar-rename-notice").map((n) => n.querySelector("p")!.textContent);

  const RETRIED = "Renamed web to app in the zed profile. The mid profile changed since, so it wasn't retried.";
  it.each<[string, Record<string, string>, string | null]>([
    ["leaves a profile whose Sessions moved elsewhere", { mid: "other" }, RETRIED],
    ["leaves a profile with another Session now in the Group", { mid: "web", mid2: "web" }, RETRIED],
    ["leaves a profile whose Sessions are stored under another spelling now", { mid: "/web" }, RETRIED],
    ["counts a profile whose Sessions reached the new name", { mid: "app" }, null],
  ])("Retry after an unconfirmed write %s, and renames the profile not tried", async (_n, midNow, said) => {
    const answer = fetchSpy.getMockImplementation()!;
    const reads = () => fetchSpy.mock.calls.filter(([url]) => String(url).startsWith("/api/sessions?")).length;
    // After the 500 the mid Session is listed elsewhere, so the first run can't confirm it.
    let now: Record<string, string> = { default: "app", mid: "other", zed: "web" };
    let n = 0;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") return new Response(null, { status: [204, 500, 204][n++] });
      if (!String(url).startsWith("/api/sessions?") || reads() === 1) return answer(url, init);
      const paths = { ...now, ...(n < 2 ? { mid: "web" } : {}), ...(n >= 3 ? { zed: "app" } : {}) };
      const at = Object.entries(paths).map(([id, g]) => ws(id, { group_path: g, profile: id.replace(/\d$/, "") }));
      return listing(at.flatMap((w) => w.sessions));
    });
    renderSidebar(["default", "mid", "zed"].map((profile) => ws(profile, { group_path: "web", profile })));
    await rename("web", "app");
    expect(notices()).toEqual([`${PART} ${UNSURE}${LEFT}`]);
    now = { default: "app", zed: "web", ...midNow };
    fireEvent.click(screen.getByRole("button", { name: "Retry in the mid and zed profiles" }));
    await waitFor(() => expect(renames()).toHaveLength(3));
    await waitFor(() => expect(notices()).toEqual(said ? [said] : []));
    // The mid profile is never written again: only its recorded Sessions count, and they aren't where they were.
    expect(renames().map((x) => x.source.profile)).toEqual(["default", "mid", "zed"]);
  });

  it.each<[string, (s: SessionResponse[]) => SessionResponse[]]>([
    ["respelled", (s) => s.map((x) => ({ ...x, group_path: "/web" }))],
    ["joined by another Session", (s) => [...s, ...ws("x", { group_path: "web" }).sessions]],
  ])("reports an answered rename as unconfirmed when the Group was %s just before it", async (_n, change) => {
    const answer = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH" && renames().length === 1) listed = change(listed);
      return answer(url, init);
    });
    renderSidebar(["default", "work"].map((profile) => ws(profile, { group_path: "web", profile })));
    await rename("web", "app");
    const said = "Couldn't confirm renaming web to app in the default profile, so the work profile wasn't tried.";
    expect(notices()).toEqual([said]);
  });

  it("leaves a later profile that gained a group at the new name while an earlier one was renamed", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    let written = false;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") written = true;
      if (String(url) !== "/api/sessions?state=all" || !written) return answer(url, init);
      // Another client made an empty /app in the work profile while the default profile's write ran.
      const groups = { group_order: { work: ["/app"] } };
      return Response.json({ sessions: listed, workspace_ordering: [], ...groups }, { headers: LISTED });
    });
    renderSidebar(["default", "work"].map((profile) => ws(profile, { group_path: "web", profile })));
    await rename("web", "app");
    const said =
      "Renamed web to app in the default profile. The work profile has a group named app now, so it wasn't renamed.";
    expect(notices()).toEqual([said]);
    expect(renames().map((r) => r.source.profile)).toEqual(["default"]);
    // That group is the work profile's own, so Retry won't put the rename under it.
    fireEvent.click(screen.getByRole("button", { name: "Retry in the work profile" }));
    const refused = "The work profile already has a group named app.";
    expect((await screen.findByTestId("sidebar-rename-notice-refusal")).textContent).toBe(refused);
    expect(renames()).toHaveLength(1);
  });

  it("leaves a later profile whose Group changed while an earlier one was renamed", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") listed = [...listed, ...ws("x", { group_path: "web", profile: "work" }).sessions];
      return answer(url, init);
    });
    renderSidebar(["default", "work"].map((profile) => ws(profile, { group_path: "web", profile })));
    await rename("web", "app");
    const said = "Renamed web to app in the default profile. The work profile changed since, so it wasn't renamed.";
    expect(notices()).toEqual([said]);
    expect(renames().map((r) => r.source.profile)).toEqual(["default"]);
  });

  const MOVED = { status: 409, headers: { "AoE-Error-Code": "group_membership_changed" } };
  it.each<[string, number, string]>([
    [
      "the first profile",
      0,
      "A session joined or left this group while it was being renamed, so nothing was renamed. Try again.",
    ],
    [
      "a later profile",
      1,
      "Renamed web to app in the default profile. The work profile changed since, so it wasn't renamed.",
    ],
  ])("reports the Daemon finding the Sessions changed at the write to %s", async (_n, at, said) => {
    const answer = fetchSpy.getMockImplementation()!;
    // The call is recorded before it is answered, so the write at index `at` sees `at + 1` writes.
    fetchSpy.mockImplementation(async (url, init) =>
      init?.method === "PATCH" && renames().length === at + 1 ? new Response(null, MOVED) : answer(url, init),
    );
    renderSidebar(["default", "work"].map((profile) => ws(profile, { group_path: "web", profile })));
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    if (at === 0) expect((await screen.findByRole("alert")).textContent).toBe(said);
    else await waitFor(() => expect(notices()).toEqual([said]));
    expect(renames()).toHaveLength(at + 1);
  });

  it("reads again after a later profile finds its Sessions changed, and leaves a profile that gained the new name", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method !== "PATCH" || renames().length !== 2) return answer(url, init);
      // Another client moved the mid Session to /app in the zed profile, so the Daemon refuses mid's write.
      listed = listed.map((s) => (s.profile === "mid" ? { ...s, profile: "zed", group_path: "/app" } : s));
      return new Response(null, MOVED);
    });
    renderSidebar(["default", "mid", "zed"].map((profile) => ws(profile, { group_path: "web", profile })));
    await rename("web", "app");
    const said = [
      "Renamed web to app in the default profile.",
      "The mid profile changed since, so it wasn't renamed.",
      "The zed profile has a group named app now, so it wasn't renamed.",
    ];
    expect(notices()).toEqual([said.join(" ")]);
    expect(renames().map((r) => r.source.profile)).toEqual(["default", "mid"]);
  });

  it("keeps each partial rename's notice until that rename finishes or it is dismissed", async () => {
    partial();
    const at = (team: string, web: string) => [
      ws("a", { group_path: team }),
      ws("b", { group_path: "team", profile: "work" }),
      ws("c", { group_path: web }),
      ws("d", { group_path: "web", profile: "work" }),
    ];
    const { rerender } = render(sidebar(at("team", "web"), sidebarProps(at("team", "web"))));
    await rename("team", "crew");
    rerender(sidebar(at("crew", "web"), sidebarProps(at("crew", "web"))));
    await rename("web", "app");
    rerender(sidebar(at("crew", "app"), sidebarProps(at("crew", "app"))));
    expect(notices()).toEqual([expect.stringMatching(/^Renamed web/), expect.stringMatching(/^Renamed team/)]);
    // Renaming what is left of team is another rename: both results stay.
    await rename("team", "squad");
    expect(notices()).toHaveLength(2);
    fireEvent.click(within(screen.getAllByTestId("sidebar-rename-notice")[0]).getByRole("button", { name: "Dismiss" }));
    expect(notices()).toEqual([expect.stringMatching(/^Renamed team/)]);
  });

  it("keeps an unconfirmed rename's notice when the same rename then goes through", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    let patches = 0;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") return new Response(null, { status: patches++ ? 204 : 500 });
      if (!String(url).startsWith("/api/sessions?")) return answer(url, init);
      // Only the second write lands; the list after the first still shows the old path.
      const sessions = [ws("a", { group_path: patches > 1 ? "app" : "web" })].flatMap((w) => w.sessions);
      const headers = { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": String(patches + 1) };
      return Response.json({ sessions, workspace_ordering: [] }, { headers });
    });
    renderSidebar([ws("a", { group_path: "web" })]);
    await rename("web", "app");
    expect(notices()).toEqual([expect.stringContaining("Couldn't confirm")]);
    await rename("web", "app");
    expect(notices()).toEqual([expect.stringContaining("Couldn't confirm")]);
  });

  it.each<[string, () => Response, string]>([
    ["the Daemon can't be reached", () => new Response(null, { status: 500 }), "Couldn't reach the Daemon."],
    [
      "another profile made its own crew",
      () => listing([...listed, ...ws("z", { group_path: "crew", profile: "zed" }).sessions]),
      "The zed profile already has a group named crew.",
    ],
    [
      "the renamed profile stored an empty /crew of its own",
      () =>
        Response.json(
          { sessions: listed, workspace_ordering: [], group_order: { default: ["crew", "/crew"] } },
          { headers: LISTED },
        ),
      "The default profile already has a group named crew.",
    ],
    [
      "the renamed profile stored an empty 'crew ' of its own, with a trailing space",
      () =>
        Response.json(
          { sessions: listed, workspace_ordering: [], group_order: { default: ["crew", "crew "] } },
          { headers: LISTED },
        ),
      "The default profile already has a group named crew.",
    ],
    [
      "the renamed profile stored an empty 'crew/' of its own",
      () =>
        Response.json(
          { sessions: listed, workspace_ordering: [], group_order: { default: ["crew", "crew/"] } },
          { headers: LISTED },
        ),
      "The default profile already has a group named crew.",
    ],
  ])("keeps what a partial rename did when its Retry can't run: %s", async (_n, list, reason) => {
    partial();
    renderSidebar([ws("a", { group_path: "team" }), ws("b", { group_path: "team", profile: "work" })]);
    await rename("team", "crew");
    const [said] = notices();
    const answer = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation(async (url, init) =>
      String(url) === "/api/sessions?state=all" ? list() : answer(url, init),
    );
    fireEvent.click(screen.getByRole("button", { name: "Retry in the work profile" }));
    expect((await screen.findByTestId("sidebar-rename-notice-refusal")).textContent).toBe(reason);
    expect(notices()).toEqual([said]);
    expect(renames()).toHaveLength(2);
  });

  it("retries a refused profile from the path its Sessions are stored under, a trailing space included", async () => {
    partial();
    renderSidebar([ws("a", { group_path: "web" }), ws("b", { group_path: "web ", profile: "work" })]);
    await rename("web", "app");
    expect(notices()).toEqual([expect.stringMatching(/^Renamed web to app in the default profile\./)]);
    fireEvent.click(screen.getByRole("button", { name: "Retry in the work profile" }));
    await waitFor(() => expect(notices()).toEqual([]));
    expect(renames().map((r) => [r.source.profile, r.source.path])).toEqual([
      ["default", "web"],
      ["work", "web "],
      ["work", "web "],
    ]);
  });

  it("leaves a right-click in the rename field to the browser", () => {
    renderSidebar([ws("a", { group_path: "team" })]);
    const field = openRename("team");
    expect(fireEvent.contextMenu(field)).toBe(true);
    expect(screen.queryByTestId("sidebar-group-context-menu-rename")).toBeNull();
  });

  it("retries a partial rename from its notice when no header for the old Group is left", async () => {
    partial();
    const before = [ws("a", { group_path: "team" }), ws("b", { group_path: "team/child", profile: "work" })];
    const { rerender } = render(sidebar(before, sidebarProps(before)));
    await rename("team", "crew");
    const after = [ws("a", { group_path: "crew" }), ws("b", { group_path: "team/child", profile: "work" })];
    rerender(sidebar(after, sidebarProps(after)));
    const names = screen.getAllByTestId("sidebar-group-header").map((h) => h.textContent ?? "");
    expect(names.filter((t) => t.startsWith("team") && !t.includes("/"))).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Retry in the work profile" }));
    await waitFor(() => expect(notices()).toEqual([]));
    // The third write, the first of this run, lands: only the work profile is tried again.
    expect(renames().at(-1)).toEqual({
      source: { profile: "work", path: "team" },
      target: { profile: "work", path: "crew" },
      expected_session_ids: ["s-b"],
    });
    expect(renames()).toHaveLength(3);
  });

  it.each([
    ["never loaded", false],
    ["loaded", true],
  ])("renames a profile whose only Session in the Group is trashed, with the trash %s", async (_n, loaded) => {
    const trashed = ws("t", { group_path: "web", profile: "work", trashed_at: "2026-01-01T00:00:00Z" });
    const shown = [ws("a", { group_path: "web" }), ...(loaded ? [trashed] : [])];
    renderSidebar(shown);
    listed = [shown[0], trashed].flatMap((w) => w.sessions);
    await rename("web", "app");
    expect(renames().map((r) => r.source.profile)).toEqual(["default", "work"]);
  });

  // A path is in the default profile unless it names another.
  it.each<[string, (string | [string, string])[], string[][], string | null]>([
    ["sends the stored path when the Group is stored with a leading slash", ["/web"], [["/web", "/app"]], null],
    [
      "keeps each profile's stored parent of a nested Group",
      ["/team/web", "team/x", [" team/web", "work"]],
      [
        ["/team/web", "/team/app"],
        [" team/web", " team/app"],
      ],
      null,
    ],
    ["refuses a Group stored under two spellings in one profile", ["web", "/web"], [], "stored as both web and /web"],
    [
      "sends each profile the path its Sessions are stored under, a trailing space included",
      ["web", ["web ", "work"]],
      [
        ["web", "app"],
        ["web ", "app"],
      ],
      null,
    ],
    [
      "refuses a Group when a profile stores another Session under the path it would send",
      ["web", ["web ", "work"], ["web /child", "work"]],
      [],
      'In the work profile, a session in "web /child" is stored under this group too',
    ],
  ])("%s", async (_n, paths, sent, refused) => {
    renderSidebar(
      paths.map((p, i) => {
        const [group_path, profile] = typeof p === "string" ? [p] : p;
        return ws(`w${i}`, profile ? { group_path, profile } : { group_path });
      }),
    );
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    if (refused) expect((await screen.findByRole("alert")).textContent).toContain(refused);
    else await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    expect(renames().map((r) => [r.source.path, r.target.path])).toEqual(sent);
  });

  it("moves the folds, keeping the old ones, when the first write can't be confirmed", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    const before = ["default", "work"].map((profile) => ws(profile, { group_path: "web", profile }));
    // The list still shows the old paths, as one published before the write committed would.
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method === "PATCH") return new Response(null, { status: 500 });
      if (!String(url).startsWith("/api/sessions?")) return answer(url, init);
      const headers = { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "2" };
      return Response.json({ sessions: before.flatMap((w) => w.sessions), workspace_ordering: [] }, { headers });
    });
    const onGroupRenamed = vi.fn();
    renderSidebar(before, { onGroupRenamed });
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect((await screen.findByTestId("sidebar-rename-notice")).textContent).toContain("Couldn't confirm");
    expect(onGroupRenamed).toHaveBeenCalledWith("web", "app", { keepOld: true, clearNew: true });
    expect(renames()).toHaveLength(1);
  });

  it("focuses the renamed header when a refresh removes the old one before the last write", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    let finish = (_: Response) => {};
    let patches = 0;
    fetchSpy.mockImplementation(async (url, init) => {
      if (init?.method !== "PATCH") return answer(url, init);
      if (patches++ === 0) return answer(url, init);
      return new Promise<Response>((done) => (finish = done)).then(() => answer(url, init));
    });
    const before = [ws("a", { group_path: "team" }), ws("b", { group_path: "team/child", profile: "work" })];
    const { rerender } = render(sidebar(before, sidebarProps(before)));
    const field = openRename("team");
    fireEvent.change(field, { target: { value: "crew" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(renames()).toHaveLength(2));
    // The first profile's move is published while the second is still being written.
    const mid = [ws("a", { group_path: "crew" }), ws("b", { group_path: "team/child", profile: "work" })];
    rerender(sidebar(mid, sidebarProps(mid)));
    const renamed = within(header("crew")).getByRole("button", { expanded: true });
    await waitFor(() => expect(document.activeElement).toBe(renamed));
    await act(async () => finish(new Response(null, { status: 204 })));
  });

  it("hands focus to the second of two pending renames when the first finishes while its field has focus", async () => {
    const answer = fetchSpy.getMockImplementation()!;
    const writes: ((r: Response) => void)[] = [];
    fetchSpy.mockImplementation(async (url, init) =>
      init?.method === "PATCH"
        ? new Promise<Response>((done) => writes.push(done)).then(() => answer(url, init))
        : answer(url, init),
    );
    const before = [ws("a", { group_path: "alpha" }), ws("b", { group_path: "beta" })];
    const { rerender } = render(sidebar(before, sidebarProps(before)));
    const first = openRename("alpha");
    fireEvent.change(first, { target: { value: "one" } });
    fireEvent.keyDown(first, { key: "Enter" });
    await waitFor(() => expect(writes).toHaveLength(1));
    fireEvent.contextMenu(header("beta"));
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-rename"));
    const second = within(header("beta")).getByRole("textbox", { name: "Group name" });
    fireEvent.change(second, { target: { value: "two" } });
    fireEvent.keyDown(second, { key: "Enter" });
    await waitFor(() => expect(writes).toHaveLength(2));
    expect(document.activeElement).toBe(second);
    await act(async () => writes[0](new Response(null, { status: 204 })));
    await act(async () => writes[1](new Response(null, { status: 204 })));
    const after = [ws("a", { group_path: "one" }), ws("b", { group_path: "two" })];
    rerender(sidebar(after, sidebarProps(after)));
    const renamed = within(header("two")).getByRole("button", { expanded: true });
    await waitFor(() => expect(document.activeElement).toBe(renamed));
  });

  it("gives focus to the filter menu when the renamed Group's header is filtered out", async () => {
    const before = [ws("a", { group_path: "web" })];
    const { rerender } = render(sidebar(before, sidebarProps(before)));
    toggleFilter();
    const filter = screen.getByTestId("sidebar-filter-input");
    // The bar focuses its field a frame after opening; the rename starts from there.
    await waitFor(() => expect(document.activeElement).toBe(filter));
    fireEvent.change(filter, { target: { value: "web" } });
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    const after = [ws("a", { group_path: "app" })];
    rerender(sidebar(after, sidebarProps(after)));
    expect(screen.queryAllByTestId("sidebar-group-header")).toHaveLength(0);
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("sidebar-filter-menu")));
  });

  it.each([
    ["as listed", "web", ["web", "app"]],
    ["under another spelling", "/web", ["/web", "/app"]],
  ])("refuses a name an empty Group has, %s, in a later profile's fresh listing", async (_n, at, work) => {
    const workspaces = [ws("a", { group_path: "web" }), ws("b", { group_path: at, profile: "work" })];
    const answer = fetchSpy.getMockImplementation()!;
    // Made by another client since the sidebar's last list: only the rename's own read knows it.
    const stored = { constructor: ["other"], default: ["web"], work };
    fetchSpy.mockImplementation(async (url, init) =>
      String(url) === "/api/sessions?state=all"
        ? Response.json({ sessions: listed, workspace_ordering: [], group_order: stored }, { headers: LISTED })
        : answer(url, init),
    );
    renderSidebar(workspaces);
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect((await screen.findByRole("alert")).textContent).toBe("The work profile already has a group named app.");
    expect(renames()).toEqual([]);
  });

  it("offers no Rename in the compact rail", () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ sidebarCompact: true }));
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query === "(min-width: 768px)",
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    renderSidebar(TWO);
    fireEvent.contextMenu(header("team"));
    expect(screen.getByTestId("sidebar-group-context-menu-hide")).toBeTruthy();
    expect(screen.queryByTestId("sidebar-group-context-menu-rename")).toBeNull();
  });

  it("focuses the renamed Group's header when another profile gained one during the rename", async () => {
    const before = [ws("a", { group_path: "team/web" })];
    const { rerender } = render(sidebar(before, sidebarProps(before)));
    const field = openRename("web");
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    // A render before the refresh, as a status update gives, leaves the handoff for the refresh.
    rerender(sidebar(before, sidebarProps(before)));
    const after = [ws("a", { group_path: "team/app" }), ws("b", { group_path: "team/app", profile: "work" })];
    rerender(sidebar(after, sidebarProps(after)));
    const renamed = within(header("app")).getByRole("button", { expanded: true });
    await waitFor(() => expect(document.activeElement).toBe(renamed));
  });

  it("focuses the renamed header under the Repository the rename started from", async () => {
    const view = (path: string) => {
      const lists = [[ws("a", { group_path: path })], [ws("b", { group_path: path })]];
      return [lists.flat(), byRepos(lists)] as const;
    };
    const second = (name: string) =>
      screen.getAllByTestId("sidebar-group-header").filter((h) => h.textContent?.includes(name))[1]!;
    const [before, repos] = view("web");
    const { rerender } = render(sidebar(before, sidebarProps(before, repos)));
    fireEvent.contextMenu(second("web"));
    fireEvent.click(screen.getByTestId("sidebar-group-context-menu-rename"));
    const field = screen.getByRole("textbox", { name: "Group name" });
    fireEvent.change(field, { target: { value: "app" } });
    fireEvent.keyDown(field, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("textbox", { name: "Group name" })).toBeNull());
    const [after, moved] = view("app");
    rerender(sidebar(after, sidebarProps(after, moved)));
    const renamed = within(second("app")).getByRole("button", { expanded: true });
    await waitFor(() => expect(document.activeElement).toBe(renamed));
  });

  it.each<[string, Workspace[], string, number, string]>([
    // The sidebar already shows the name in this profile, so nothing is sent.
    [
      "a name in use",
      [ws("a", { group_path: "web" }), ws("b", { group_path: "app" })],
      "app",
      0,
      "The default profile already has a group named app.",
    ],
    [
      "a name only another profile has",
      [ws("a", { group_path: "web" }), ws("b", { group_path: "app", profile: "work" })],
      "app",
      0,
      "The work profile already has a group named app.",
    ],
    [
      "a slash in the name",
      [ws("a", { group_path: "web" })],
      " app/mobile ",
      0,
      "A group name can't contain /. Its parent stays as it is.",
    ],
  ])("keeps the field open with the reason after %s", async (_n, workspaces, name, sent, reason) => {
    const answer = fetchSpy.getMockImplementation()!;
    let patches = 0;
    fetchSpy.mockImplementation(async (url, init) =>
      init?.method === "PATCH" ? new Response(null, { status: patches++ === 0 ? 204 : 409 }) : answer(url, init),
    );
    renderSidebar(workspaces);
    const field = openRename("web");
    fireEvent.change(field, { target: { value: name } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect((await screen.findByRole("alert")).textContent).toBe(reason);
    expect(screen.getByRole("textbox", { name: "Group name" })).toBe(field);
    expect(renames()).toHaveLength(sent);
  });
});
