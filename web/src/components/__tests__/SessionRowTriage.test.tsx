// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { OPEN_SESSION_EVENT } from "../../lib/sessionRoute";
import { clearPendingSwitchAccount, getPendingSwitchAccount } from "../../lib/switchAccountTrigger";
import { OPEN_SWITCH_AGENT_EVENT, consumePendingSwitchAgent } from "../../lib/switchAgentTrigger";
import { firstRequest, makeSession, makeWorkspace, openRowMenu, renderRow, stubFetch } from "./fixtures";
import type { PluginUiEntry } from "../../lib/api";

const { pluginEntriesRef } = vi.hoisted(() => ({ pluginEntriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../../lib/pluginUiContext", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/pluginUiContext")>();
  return { ...actual, usePluginUiEntries: () => pluginEntriesRef.current };
});

const ws = (over: Partial<SessionResponse> = {}) => makeWorkspace("w", [makeSession(over)]);
const PAST = "2026-01-01T00:00:00Z";
const inMinutes = (m: number) => new Date(Date.now() + m * 60_000).toISOString();
const label = (text: string | RegExp) => screen.queryByLabelText(text);
const testId = (id: string) => screen.queryByTestId(id);
const click = (id: string) => fireEvent.click(screen.getByTestId(id));

let fetchSpy: ReturnType<typeof stubFetch>;
beforeEach(() => {
  pluginEntriesRef.current = [];
  fetchSpy = stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  consumePendingSwitchAgent("sess-switch-it");
});

describe("SessionRow subagents", () => {
  it("lists the newest working subagents as display-only rows with their state", () => {
    const subagents = Array.from({ length: 5 }, (_, i) => ({
      id: `c${i + 1}`,
      title: `Child ${i + 1}`,
      state: i === 4 ? ("requires_action" as const) : ("running" as const),
    }));
    renderRow(ws({ subagents, subagents_total: 6 }));
    const rows = screen.getAllByTestId("sidebar-subagent-row");
    expect(rows.map((r) => r.textContent)).toEqual(["●Child 1", "●Child 2", "●Child 3", "●Child 4", "!Child 5"]);
    expect(screen.getByText("+1 more")).not.toBeNull();
    expect(rows.every((r) => r.closest("a")?.getAttribute("data-testid") === "sidebar-session-row")).toBe(true);
    expect(screen.getByTestId("sidebar-subagent-rows").getAttribute("aria-hidden")).toBe("true");
    const link = screen.getByTestId("sidebar-session-row");
    expect(link.getAttribute("href")).not.toBeNull();
    expect(screen.queryByRole("link", { name: /Child 1/ })).toBeNull();
    const description = link
      .getAttribute("aria-describedby")!
      .split(" ")
      .map((id) => document.getElementById(id)?.textContent)
      .join(" ");
    expect(description).toContain("Child 5, needs input");
  });

  it("shows every session's subagents under its label, and leaves them to the sessions' own rows when expanded", () => {
    const sessions = [
      makeSession({ id: "a", title: "Alpha", subagents: [{ id: "c", title: "A child", state: "running" }] }),
      makeSession({ id: "b", title: "Beta", subagents: [{ id: "c", title: "B child", state: "requires_action" }] }),
    ];
    const { rerenderRow } = renderRow(makeWorkspace("w", sessions, { branch: "feat" }));
    const texts = (id: string) => screen.queryAllByTestId(id).map((r) => r.textContent);
    expect(texts("sidebar-subagent-group")).toEqual(["Alpha", "Beta"]);
    expect(texts("sidebar-subagent-row")).toEqual(["●A child", "!B child"]);
    const header = screen.getAllByTestId("sidebar-session-row")[0];
    const described = header
      .getAttribute("aria-describedby")!
      .split(" ")
      .map((id) => document.getElementById(id));
    expect(described.map((el) => el?.textContent).join(" ")).toContain(
      "Alpha: A child, working; Beta: B child, needs input",
    );

    click("sidebar-group-expand-toggle");
    expect(texts("sidebar-subagent-group")).toEqual([]);
    expect(texts("sidebar-subagent-row")).toEqual(["●A child", "!B child"]);
    expect(header.getAttribute("aria-describedby") ?? "").not.toContain("subagent-summary");
    const ids = [...document.querySelectorAll("[id^='subagent-summary-']")].map((el) => el.id);
    expect(ids).toEqual(["subagent-summary-a", "subagent-summary-b"]);

    // Down to one session the toggle is gone, so the row lists its subagents again.
    rerenderRow(makeWorkspace("w", sessions.slice(0, 1), { branch: "feat" }));
    expect(texts("sidebar-subagent-row")).toEqual(["●A child"]);
  });
});

describe("SessionRow chips", () => {
  it("shows the snooze remaining time and the payload rate-limit park", () => {
    renderRow(ws({ snoozed_until: inMinutes(90) }));
    expect(label("Snoozed")!.textContent).toMatch(/1h/);
    cleanup();
    renderRow(
      ws({ view: "structured", rate_limit: { status: "limited", resets_at: "2099-01-01T00:00:00Z", kind: "usage" } }),
    );
    expect(screen.getByTitle(/Rate-limited/)).not.toBeNull();
  });

  it("says a sandbox image is being built", () => {
    renderRow(ws({ sandbox_image_building: true, sandbox_image_error: "build_failed" }));
    expect(screen.getByText("Building the sandbox image")).not.toBeNull();
    expect(screen.queryByTitle(/Couldn't add the plugin's tools/)).toBeNull();
  });

  it("says why a sandbox runs its base image", () => {
    renderRow(ws({ sandbox_image_error: "build_failed" }));
    expect(screen.getByTitle(/Couldn't add the plugin's tools/)).not.toBeNull();
    expect(testId("sidebar-image-error-line")!.textContent).toMatch(/Couldn't add the plugin's tools/);

    const row = screen.getByTestId("sidebar-session-row");
    // jsdom has no input modality, so say this focus came from the keyboard.
    const matches = vi.spyOn(row, "matches").mockReturnValue(true);
    act(() => row.focus());
    expect(matches).toHaveBeenCalledWith(":focus-visible");
    matches.mockRestore();
    expect(screen.getByRole("tooltip").textContent).toMatch(/Couldn't add the plugin's tools/);

    for (const dismissed of ["archived_at", "trashed_at"]) {
      cleanup();
      renderRow(ws({ sandbox_image_error: "build_failed", [dismissed]: "2026-01-01T00:00:00Z" }));
      expect(screen.queryByTitle(/Couldn't add the plugin's tools/)).toBeNull();
      expect(testId("sidebar-image-error-line")).toBeNull();
    }
  });
});

describe("SessionRow source link", () => {
  const suggestion = {
    provider_id: "github",
    provider_name: "GitHub",
    id: "issue-1",
    source_url: "https://github.com/acme/repo/issues/1",
  };

  it("links the provider chip to the associated record without activating the row", () => {
    const onActivate = vi.fn();
    renderRow(ws({ suggestion }), { onActivate });
    const link = testId("sidebar-session-source-link")!;
    expect(link.getAttribute("href")).toBe(suggestion.source_url);
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("title")).toBe("Open in GitHub");
    expect(link.getAttribute("aria-label")).toBe("Open in GitHub");
    fireEvent.click(link);
    expect(onActivate).not.toHaveBeenCalled();
  });

  it("offers the record in the row menu and omits links that are not http(s)", () => {
    openRowMenu(ws({ suggestion }));
    const item = testId("sidebar-context-menu-open-source")!;
    expect(item.getAttribute("href")).toBe(suggestion.source_url);
    expect(item.getAttribute("target")).toBe("_blank");
    expect(item.textContent).toContain("Open in GitHub");
    cleanup();
    openRowMenu(ws({ suggestion: { ...suggestion, source_url: "javascript:alert(1)" } }));
    expect(testId("sidebar-session-source-link")).toBeNull();
    expect(testId("sidebar-context-menu-open-source")).toBeNull();
  });

  it("offers links carried by plugin row status entries in the row menu", () => {
    pluginEntriesRef.current = [
      {
        plugin_id: "acme.linear",
        plugin_name: "Linear",
        slot: "row-badge",
        id: "issue",
        session_id: "s1",
        payload: { items: [{ text: "◐", tooltip: "ENG-42", href: "https://linear.app/acme/issue/ENG-42" }] },
      },
      {
        plugin_id: "acme.reminder",
        plugin_name: "Reminders",
        slot: "row-column",
        id: "due",
        session_id: "s1",
        payload: { text: "Today", href: "https://reminders.example/1" },
      },
    ] as PluginUiEntry[];
    openRowMenu(ws());
    const linear = screen.getByRole("menuitem", { name: /Open ENG-42 in Linear/ });
    expect(linear.getAttribute("href")).toBe("https://linear.app/acme/issue/ENG-42");
    expect(linear.getAttribute("target")).toBe("_blank");
    const reminder = screen.getByRole("menuitem", { name: /Open Today in Reminders/ });
    expect(reminder.getAttribute("href")).toBe("https://reminders.example/1");
    cleanup();
    pluginEntriesRef.current = [
      {
        plugin_id: "acme.linear",
        plugin_name: "Linear",
        slot: "row-badge",
        id: "issue",
        session_id: "s1",
        payload: { text: "◐", href: "javascript:alert(1)" },
      },
    ] as PluginUiEntry[];
    openRowMenu(ws());
    expect(screen.queryByRole("menuitem", { name: /Open in Linear/ })).toBeNull();
  });
});

describe("SessionRow row tags", () => {
  it("titles the queued chip with what the queue waits on, when every session with messages agrees", () => {
    const chip = () => screen.queryByLabelText(/queued/);
    renderRow(ws({ view: "structured", queued_count: 1, queue_reason: "compacting" }));
    expect(chip()?.getAttribute("aria-label")).toBe("1 queued · sends after compacting");
    expect(chip()?.getAttribute("title")).toBe("1 queued message · sends after compacting");
    cleanup();
    renderRow(ws({ view: "structured", queued_count: 2 }));
    expect(chip()?.getAttribute("title")).toBe("2 queued messages");
    cleanup();
    const mixed = [
      makeSession({ id: "a", view: "structured", queued_count: 1, queue_reason: "compacting" }),
      makeSession({ id: "b", view: "structured", queued_count: 1, queue_reason: "cancelling" }),
    ];
    renderRow(makeWorkspace("w", mixed));
    expect(chip()?.getAttribute("title")).toBe("2 queued messages");
    cleanup();
    // A reason with nothing queued shows no chip.
    renderRow(ws({ view: "structured", queue_reason: "compacting" }));
    expect(chip()).toBeNull();
  });
});

describe("SessionRow unread", () => {
  it.each([false, true])("unread=%s toggles in place and PATCHes the opposite", async (unread) => {
    const next = !unread;
    openRowMenu(ws({ id: "sess-u", unread }));
    const toggle = () => testId("sidebar-context-menu-unread")!;
    expect(toggle().getAttribute("aria-pressed")).toBe(String(unread));
    click("sidebar-context-menu-unread");
    // The dot and the toggle flip optimistically before the PATCH lands, with the menu still open.
    await vi.waitFor(() => expect(testId("sidebar-unread-dot") != null).toBe(next));
    expect(toggle().getAttribute("aria-pressed")).toBe(String(next));
    expect(testId("sidebar-context-menu")).not.toBeNull();
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    expect(firstRequest(fetchSpy)).toEqual({
      url: "/api/sessions/sess-u/unread",
      method: "PATCH",
      body: { unread: next },
    });
  });
});

describe("SessionRow context menu", () => {
  it.each([
    // Archiving or snoozing a pinned session clears the pin server-side, as in the TUI.
    ["pinned", { pinned_at: PAST }, ["Pinned", "Archive", "Snooze"], []],
    ["archived", { archived_at: PAST }, ["Unarchive"], ["Pin", "Snooze"]],
    ["snoozed", { snoozed_until: inMinutes(60) }, ["Unsnooze"], ["Pin", "Archive"]],
    ["live", {}, ["Pin", "Archive", "Snooze"], []],
  ] as [string, Partial<SessionResponse>, string[], string[]][])("%s row triage items", (_n, over, has, lacks) => {
    const text = openRowMenu(ws(over)).textContent;
    for (const t of has) expect(text).toContain(t);
    for (const t of lacks) expect(text).not.toContain(t);
  });
});

describe("SessionRow focus-mode entries", () => {
  const originalLocation = Object.getOwnPropertyDescriptor(window, "location")!;
  afterEach(() => {
    Object.defineProperty(window, "location", originalLocation);
    vi.restoreAllMocks();
  });
  const pointer = (coarse: boolean) =>
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: coarse && query === "(pointer: coarse)", media: query })),
    );

  it("shows the session alone in this window, or opens it in its own window, from More", () => {
    pointer(false);
    const replace = vi.fn();
    Object.defineProperty(window, "location", { configurable: true, value: { ...window.location, replace } });
    const open = vi.spyOn(window, "open").mockReturnValue(null);

    openRowMenu(ws({ id: "s 1" }), { expandMore: false });
    const group = document.getElementById(
      screen.getByTestId("sidebar-context-menu-more").getAttribute("aria-controls")!,
    )!;
    expect(group.contains(testId("sidebar-context-menu-show-only"))).toBe(true);
    expect(testId("sidebar-context-menu-show-only")!.textContent).toBe("Show only this Session");
    expect(testId("sidebar-context-menu-own-window")!.textContent).toBe("Open in its own window");

    click("sidebar-context-menu-show-only");
    expect(replace).toHaveBeenCalledWith("/session/s%201?focus=1");
    expect(testId("sidebar-context-menu")).toBeNull();

    fireEvent.contextMenu(screen.getByTestId("sidebar-session-row"));
    click("sidebar-context-menu-more");
    click("sidebar-context-menu-own-window");
    expect(open).toHaveBeenCalledWith("/session/s%201?focus=1", "_blank", "noopener");
    expect(replace).toHaveBeenCalledTimes(1);
  });
});

describe("SessionRow triage actions", () => {
  it.each([
    ["Pin", {}, "sidebar-context-menu-pin", "pin", { pinned: true }],
    ["Unpin", { pinned_at: PAST }, "sidebar-context-menu-pin", "pin", { pinned: false }],
    ["Archive", {}, "sidebar-context-menu-archive", "archive", { archived: true, kill_pane: true }],
    [
      "Unarchive",
      { archived_at: PAST },
      "sidebar-context-menu-archive",
      "archive",
      { archived: false, kill_pane: true },
    ],
    ["Unsnooze", { snoozed_until: inMinutes(60) }, "sidebar-context-menu-unsnooze", "snooze", { minutes: null }],
  ] as [string, Partial<SessionResponse>, string, string, unknown][])(
    "%s PATCHes its endpoint",
    async (_n, over, item, path, body) => {
      openRowMenu(ws({ id: "sess-it", ...over }));
      click(item);
      await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalled());
      expect(firstRequest(fetchSpy)).toEqual({ url: `/api/sessions/sess-it/${path}`, method: "PATCH", body });
    },
  );

  it.each([
    ["Pin", "sidebar-context-menu-pin", "Pinned"],
    ["Archive", "sidebar-context-menu-archive", "Archived"],
  ])("%s shows its chip optimistically and reverts it on failure", async (_n, item, chip) => {
    let fail = () => {};
    fetchSpy.mockImplementation(
      () => new Promise((resolve) => (fail = () => resolve(new Response("nope", { status: 500 })))),
    );
    openRowMenu(ws({ id: "sess-fail" }));
    click(item);
    // Regression: the chip must read the optimistic state, not wait for the poll.
    await vi.waitFor(() => expect(label(chip)).not.toBeNull());
    // Pin toggles in place; Archive moves the row out of view, so it closes the menu.
    expect(testId("sidebar-context-menu") != null).toBe(item === "sidebar-context-menu-pin");
    fail();
    await vi.waitFor(() => expect(label(chip)).toBeNull());
  });

  it("Snooze… opens the modal without a request", () => {
    openRowMenu(ws());
    click("sidebar-context-menu-snooze");
    expect(testId("snooze-modal")).not.toBeNull();
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("Switch agent navigates to the session and requests the dialog", () => {
    const events: string[] = [];
    const record = (e: Event) => events.push(`${e.type}:${(e as CustomEvent).detail.sessionId}`);
    window.addEventListener(OPEN_SESSION_EVENT, record);
    window.addEventListener(OPEN_SWITCH_AGENT_EVENT, record);
    try {
      openRowMenu(ws({ id: "sess-switch-it", view: "structured" }));
      click("sidebar-context-menu-switch-agent");
      expect(events).toEqual([`${OPEN_SESSION_EVENT}:sess-switch-it`, `${OPEN_SWITCH_AGENT_EVENT}:sess-switch-it`]);
      expect(fetchSpy).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(OPEN_SESSION_EVENT, record);
      window.removeEventListener(OPEN_SWITCH_AGENT_EVENT, record);
    }
  });

  it("Switch account is offered on live structured sessions only and latches the dialog request", () => {
    // Terminal, archived and trashed rows never mount the dialog, so a latch would strand.
    for (const overrides of [
      { view: "terminal" as const },
      { view: "structured" as const, archived_at: PAST },
      { view: "structured" as const, trashed_at: PAST },
      // A failover already swapping the account would race a manual restart.
      { view: "structured" as const, rate_limit_failover_to: "claude-b" },
    ]) {
      openRowMenu(ws({ id: "sess-acct", ...overrides }));
      expect(testId("sidebar-context-menu-switch-account")).toBeNull();
      cleanup();
    }

    openRowMenu(ws({ id: "sess-acct", view: "structured" }));
    click("sidebar-context-menu-switch-account");
    expect(getPendingSwitchAccount()).toBe("sess-acct");
    expect(fetchSpy).not.toHaveBeenCalled();
    clearPendingSwitchAccount();
  });

  it("New Session opens the wizard with main_repo_path over project_path (#2023)", () => {
    const onCreateSession = vi.fn();
    openRowMenu(ws({ project_path: "/p", main_repo_path: "/repos/work" }), { onCreateSession });
    click("sidebar-context-menu-new-session");
    expect(onCreateSession).toHaveBeenCalledWith("/repos/work");
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});

describe("the row's ⋯", () => {
  const actions = () => testId("sidebar-row-actions") as HTMLButtonElement | null;
  const menuText = () => testId("sidebar-context-menu")?.textContent ?? null;
  const nextFrame = () => act(() => new Promise<void>((r) => requestAnimationFrame(() => r())));

  it("opens the right-click menu, and Escape from the menu or the ⋯ closes it with focus back on the ⋯", async () => {
    renderRow(ws());
    fireEvent.contextMenu(testId("sidebar-session-row")!);
    const rightClick = menuText();
    expect(rightClick).not.toBeNull();
    fireEvent.keyDown(testId("sidebar-context-menu")!, { key: "Escape" });
    expect(menuText()).toBeNull();
    expect(fireEvent.contextMenu(actions()!), "right-click on the ⋯ opens the row's menu, not the browser's").toBe(
      false,
    );
    expect(menuText()).toBe(rightClick);
    fireEvent.keyDown(testId("sidebar-context-menu")!, { key: "Escape" });
    expect(menuText()).toBeNull();

    actions()!.focus();
    fireEvent.click(actions()!, { detail: 0 });
    expect(menuText()).toBe(rightClick);
    expect(actions()!.getAttribute("aria-expanded")).toBe("true");
    // The actions are a plain popup like the sidebar's others, not a menu.
    expect(actions()!.getAttribute("aria-haspopup")).toBeNull();
    await nextFrame();
    const menu = testId("sidebar-context-menu")!;
    expect(menu.contains(document.activeElement)).toBe(true);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(menuText()).toBeNull();
    expect(document.activeElement).toBe(actions());

    fireEvent.click(actions()!, { detail: 1 });
    expect(menuText()).toBe(rightClick);
    fireEvent.keyDown(actions()!, { key: "Escape" });
    expect(menuText()).toBeNull();

    // A mouse open closed by a click elsewhere leaves focus where the click put it, not on the ⋯.
    actions()!.blur();
    fireEvent.click(actions()!, { detail: 1 });
    expect(menuText()).toBe(rightClick);
    await nextFrame();
    fireEvent.click(document.body);
    expect(menuText()).toBeNull();
    expect(document.activeElement, "a mouse open gives the ⋯ no focus on close").toBe(document.body);
  });
});
