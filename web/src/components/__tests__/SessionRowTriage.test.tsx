// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { OPEN_SESSION_EVENT } from "../../lib/sessionRoute";
import { clearPendingSwitchAccount, getPendingSwitchAccount } from "../../lib/switchAccountTrigger";
import { OPEN_SWITCH_AGENT_EVENT, consumePendingSwitchAgent } from "../../lib/switchAgentTrigger";
import { appEscape, firstRequest, makeSession, makeWorkspace, openRowMenu, renderRow, stubFetch } from "./fixtures";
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

describe("SessionRow chips", () => {
  it.each([
    ["pinned", { pinned_at: PAST }, ["Pinned"], ["Archived", "Snoozed"]],
    ["archived", { archived_at: PAST }, ["Archived"], ["Pinned", "Snoozed"]],
    // Archive wins visually when both flags surface.
    ["archived and snoozed", { archived_at: PAST, snoozed_until: "2099-01-01T00:00:00Z" }, ["Archived"], ["Snoozed"]],
    ["smart_rename pending", { view: "structured", smart_rename: "pending" }, ["Will auto-name"], ["Naming"]],
    ["smart_rename running", { view: "structured", smart_rename: "running" }, ["Naming"], ["Will auto-name"]],
    ["smart_rename inactive", { view: "structured", smart_rename: "inactive" }, [], ["Naming", "Will auto-name"]],
    ["worker stopping", { view: "structured", acp_worker_state: "stopping" }, ["Stopping"], []],
    [
      "worker resuming",
      { view: "structured", acp_worker_state: "resuming", acp_worker_start: { kind: "resume", started_at: PAST } },
      ["Resuming"],
      ["Starting"],
    ],
    [
      "worker on its first start",
      { view: "structured", acp_worker_state: "resuming", acp_worker_start: { kind: "first_start", started_at: PAST } },
      ["Starting"],
      ["Resuming"],
    ],
    ["armed monitor", { monitor_active: true, monitor_description: "clippy passes" }, ["Monitoring clippy passes"], []],
    ["no monitor", {}, [], [/^Monitoring/]],
  ] as [string, Partial<SessionResponse>, (string | RegExp)[], (string | RegExp)[]][])(
    "%s",
    (_name, over, present, absent) => {
      renderRow(ws(over));
      for (const l of present) expect(label(l)).not.toBeNull();
      for (const l of absent) expect(label(l)).toBeNull();
    },
  );

  it("names the created-without-setup chip in the row's accessible name, and shows only its icon", () => {
    renderRow(ws({ created_without_setup: true }));
    expect(screen.getByRole("link", { name: /Created without setup/ })).toBeTruthy();
    const chip = screen.getByTitle("Created without setup");
    const visible = Array.from(chip.childNodes).filter(
      (n) => !(n instanceof SVGElement) && !(n instanceof Element && n.classList.contains("sr-only")),
    );
    expect(visible).toEqual([]);
    cleanup();
    renderRow(ws());
    expect(screen.queryByRole("link", { name: /Created without setup/ })).toBeNull();
  });

  it("shows the snooze remaining time and the payload rate-limit park", () => {
    renderRow(ws({ snoozed_until: inMinutes(90) }));
    expect(label("Snoozed")!.textContent).toMatch(/1h/);
    cleanup();
    renderRow(
      ws({ view: "structured", rate_limit: { status: "limited", resets_at: "2099-01-01T00:00:00Z", kind: "usage" } }),
    );
    expect(screen.getByTitle(/Rate-limited/)).not.toBeNull();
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
    const linear = screen.getByRole("menuitem", { name: /Open in Linear: ENG-42/ });
    expect(linear.getAttribute("href")).toBe("https://linear.app/acme/issue/ENG-42");
    expect(linear.getAttribute("target")).toBe("_blank");
    const reminder = screen.getByRole("menuitem", { name: /Open in Reminders: Today/ });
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

  it("renders a compact branch tag instead of the branch subtitle, and nothing for none", () => {
    const branched = makeWorkspace("w", [makeSession({ branch: "feature/web-row-tag" })], {
      branch: "feature/web-row-tag",
    });
    const { rerenderRow } = renderRow(branched, { rowTagMode: "branch" });
    expect(testId("sidebar-session-row-tag")!.textContent).toBe("[web-row-tag]");
    expect(screen.queryByText("feature/web-row-tag")).toBeNull();
    rerenderRow(branched, { rowTagMode: "none" });
    expect(testId("sidebar-session-row-tag")).toBeNull();
    expect(screen.queryByText("feature/web-row-tag")).toBeNull();
  });

  it("keeps repo chips beside a multi-repo branch tag", () => {
    renderRow(
      ws({
        workspace_repos: [
          { name: "api", source_path: "/repo/api", branch: "feature/web-tags" },
          { name: "web", source_path: "/repo/web", branch: "feature/web-tags" },
        ],
      }),
    );
    expect(testId("sidebar-session-row-tag")!.textContent).toBe("[web-tags+2]");
    expect(screen.getByText("api")).not.toBeNull();
    expect(screen.getByText("web")).not.toBeNull();
  });
});

describe("SessionRow unread", () => {
  it.each([
    ["live idle unread row", {}, {}, true],
    ["archived row (#2571)", { archived_at: PAST }, {}, false],
    ["snoozed row (#2571)", { snoozed_until: inMinutes(90) }, {}, false],
    ["active row", {}, { isActive: true }, false],
    ["disabled feature", {}, { unread: false }, false],
  ])("dot on a %s: %s", (_name, over, options, shown) => {
    renderRow(ws({ unread: true, ...over }), { unread: true, ...options });
    expect(testId("sidebar-unread-dot") != null).toBe(shown);
  });

  it("hides the menu item when the feature is disabled", () => {
    openRowMenu(ws({ unread: true }), { unread: false });
    expect(testId("sidebar-context-menu-unread")).toBeNull();
  });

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
  it("keeps the rarer actions folded under a More disclosure until it is opened", () => {
    openRowMenu(ws({ view: "structured" }), { expandMore: false });
    const more = screen.getByTestId("sidebar-context-menu-more");
    const group = document.getElementById(more.getAttribute("aria-controls")!)!;
    expect(more.getAttribute("aria-expanded")).toBe("false");
    expect(group.contains(testId("sidebar-context-menu-switch-agent"))).toBe(true);
    expect(group.hidden).toBe(true);
    click("sidebar-context-menu-more");
    expect(more.getAttribute("aria-expanded")).toBe("true");
    expect(group.hidden).toBe(false);
  });

  // The row menu is a modal sheet only at phone width.
  const atViewport = (phone: boolean) =>
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: phone && query.includes("max-width"), media: query })),
    );

  it("on a desktop viewport stays a plain menu: not modal, no focus takeover, Tab not trapped", () => {
    atViewport(false);
    const menu = openRowMenu(ws({ view: "structured" }), { expandMore: false });
    expect(menu.getAttribute("role")).toBeNull();
    expect(menu.getAttribute("aria-modal")).toBeNull();
    expect(menu.contains(document.activeElement)).toBe(false);
    const items = [...menu.querySelectorAll<HTMLElement>("button")].filter((el) => !el.closest("[hidden]"));
    const last = items[items.length - 1]!;
    last.focus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(last);
    // Escape still closes it.
    fireEvent.keyDown(last, { key: "Escape" });
    expect(testId("sidebar-context-menu")).toBeNull();
  });

  it("closes when the viewport crosses the phone breakpoint while open", () => {
    const listeners: (() => void)[] = [];
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({
        matches: false,
        media: query,
        addEventListener: (_: string, fn: () => void) => listeners.push(fn),
        removeEventListener: vi.fn(),
      })),
    );
    openRowMenu(ws(), { expandMore: false });
    expect(listeners.length).toBeGreaterThan(0);
    act(() => listeners.forEach((fn) => fn()));
    expect(testId("sidebar-context-menu")).toBeNull();
  });

  it("keeps Tab and Shift+Tab inside the sheet, skipping folded actions", () => {
    atViewport(true);
    const menu = openRowMenu(ws({ view: "structured" }), { expandMore: false });
    const items = [...menu.querySelectorAll<HTMLElement>("button")].filter((el) => !el.closest("[hidden]"));
    const [first, last] = [items[0]!, items[items.length - 1]!];
    last.focus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
  });

  it("is a named modal sheet that takes focus, closes on Escape, and returns focus to the row", () => {
    atViewport(true);
    const menu = openRowMenu(ws({ title: "Fix login" }), { expandMore: false });
    expect(menu.getAttribute("role")).toBe("dialog");
    expect(menu.getAttribute("aria-modal")).toBe("true");
    expect(menu.getAttribute("aria-label")).toBe("Fix login actions");
    expect(menu.contains(document.activeElement)).toBe(true);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(testId("sidebar-context-menu")).toBeNull();
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-session-row"));
  });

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

  it.each([
    ["structured", { view: "structured" }, true],
    ["terminal", { view: "terminal" }, true],
    ["stopped terminal", { view: "terminal", status: "Stopped" }, true],
    ["archived terminal", { view: "terminal", archived_at: "2026-01-01T00:00:00Z" }, false],
    ["trashed terminal", { view: "terminal", trashed_at: "2026-01-01T00:00:00Z" }, false],
  ] as [string, Partial<SessionResponse>, boolean][])("%s row Switch agent eligibility", (_n, over, offered) => {
    openRowMenu(ws(over));
    expect(testId("sidebar-context-menu-switch-agent") !== null).toBe(offered);
  });

  it("hides write actions in read-only mode", () => {
    const text = openRowMenu(ws({ view: "structured" }), {
      readOnly: true,
      onCreateSession: vi.fn(),
    }).textContent;
    for (const t of ["Pin", "Archive", "Snooze", "Delete"]) expect(text).not.toContain(t);
    for (const id of ["switch-agent", "new-session"]) {
      expect(testId(`sidebar-context-menu-${id}`)).toBeNull();
    }
    // Showing a session alone changes nothing on the server.
    expect(testId("sidebar-context-menu-show-only")).not.toBeNull();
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

  it("drops Open in its own window on a phone, which cannot open a second window", () => {
    pointer(true);
    openRowMenu(ws());
    expect(testId("sidebar-context-menu-show-only")).not.toBeNull();
    expect(testId("sidebar-context-menu-own-window")).toBeNull();
  });

  it("offers neither for a trashed session", () => {
    pointer(false);
    openRowMenu(ws({ trashed_at: PAST }));
    expect(testId("sidebar-context-menu-show-only")).toBeNull();
    expect(testId("sidebar-context-menu-own-window")).toBeNull();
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

  it("Notify all keeps the menu open, shows the pick, and reverts on failure", async () => {
    const item = "sidebar-context-menu-notify-all";
    let fail = () => {};
    fetchSpy.mockImplementation(
      () => new Promise((resolve) => (fail = () => resolve(new Response("nope", { status: 500 })))),
    );
    openRowMenu(ws({ id: "sess-pick" }));
    click(item);
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalledOnce());
    expect(testId("sidebar-context-menu")).not.toBeNull();
    expect(testId(item)!.getAttribute("aria-pressed")).toBe("true");
    fail();
    await vi.waitFor(() => expect(testId(item)!.getAttribute("aria-pressed")).toBe("false"));
    expect(testId("sidebar-context-menu")).not.toBeNull();
  });

  it("the close button closes the menu", () => {
    openRowMenu(ws());
    click("sidebar-context-menu-close");
    expect(testId("sidebar-context-menu")).toBeNull();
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

describe("SessionRow keyboard navigation", () => {
  it("prevents page scrolling at the last row", () => {
    const { container } = renderRow(ws());
    const sidebar = document.createElement("nav");
    sidebar.setAttribute("role", "navigation");
    sidebar.setAttribute("aria-label", "Sessions sidebar");
    container.parentElement!.insertBefore(sidebar, container);
    sidebar.appendChild(container);

    const row = screen.getByTestId("sidebar-session-row");
    row.focus();
    const event = new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true });
    row.dispatchEvent(event);

    expect(event.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(row);
  });
});

describe("SessionRow mark tooltips", () => {
  it("explains marks with tooltips, not title, and describes the focused row with its glyph", () => {
    renderRow(ws({ status: "Waiting", pinned_at: PAST }));
    const row = testId("sidebar-session-row")!;
    expect(row.hasAttribute("title")).toBe(false);
    for (const id of ["sidebar-status-glyph", "sidebar-pinned-mark"]) {
      expect(testId(id)!.closest("[title]"), id).toBeNull();
    }

    // A mouse over the glyph shows what it means; a touch never does.
    const glyph = testId("sidebar-status-glyph")!;
    fireEvent.pointerEnter(glyph, { pointerType: "touch" });
    expect(screen.queryByRole("tooltip")).toBeNull();
    fireEvent.pointerEnter(glyph, { pointerType: "mouse" });
    expect(screen.getByRole("tooltip").textContent).toBe("Waiting: the Agent needs your input");
    fireEvent.pointerLeave(glyph, { pointerType: "mouse" });
    expect(screen.queryByRole("tooltip")).toBeNull();

    // Keyboard focus (jsdom has no :focus-visible) is covered by sidebar-legend.spec.ts.
    cleanup();

    renderRow(ws({ status: "Idle", unread: true }), { unread: true });
    expect(testId("sidebar-unread-dot")!.closest("[title]")).toBeNull();
    fireEvent.pointerEnter(testId("sidebar-status-glyph")!, { pointerType: "mouse" });
    expect(screen.getByRole("tooltip").textContent).toMatch(/^Unread: /);
    cleanup();

    // Attention the glyph's meaning doesn't already say gets its own line, which `title` used to carry,
    // also when an unread glyph stands in for the status glyph.
    const cases: [Parameters<typeof ws>[0], { unread?: boolean } | undefined, string][] = [
      [{ status: "Running", urgent: true }, undefined, "Running: the Agent is workingNeeds your attention"],
      [{ status: "Idle", urgent: true, unread: true }, { unread: true }, "Needs your attention"],
    ];
    for (const [over, opts, tip] of cases) {
      cleanup();
      renderRow(ws(over), opts);
      fireEvent.pointerEnter(testId("sidebar-status-glyph")!, { pointerType: "mouse" });
      expect(screen.getByRole("tooltip").textContent, JSON.stringify(over)).toContain(tip);
    }
  });

  // An Error Session second in its row: the row reads the Session whose status it shows.
  const pair = (over: Partial<SessionResponse>) =>
    over.status === "Error"
      ? makeWorkspace("w", [
          makeSession({ id: "a", status: "Stopped", last_error: "stale" }),
          makeSession({ id: "b", ...over }),
        ])
      : ws(over);
  it.each<[string, Partial<SessionResponse>, string, string | null]>([
    [
      "a recorded error",
      { status: "Error", last_error: "\nresume failed\nsecond" },
      "Errorresume failed",
      "resume failed",
    ],
    ["no recorded error", { status: "Error", last_error: null }, "Error · no details recorded", null],
    [
      "a Structured view error",
      { status: "Error", last_error: "resume failed", view: "structured" },
      "Error: the Session failed; also shown while deleting",
      null,
    ],
    ["Deleting", { status: "Deleting", last_error: "resume failed" }, "Deleting…", null],
  ])("glyph tooltip and description: %s", (_name, over, tip, described) => {
    renderRow(pair(over));
    const glyph = testId("sidebar-status-glyph")!;
    fireEvent.pointerEnter(glyph, { pointerType: "mouse" });
    expect(screen.getByRole("tooltip").textContent).toBe(tip);
    // Only a recorded error's line wraps, at a space or else mid-word.
    const bubble = screen.getByRole("tooltip").classList;
    expect([bubble.contains("whitespace-normal"), bubble.contains("break-words")]).toEqual([
      described !== null,
      described !== null,
    ]);
    const describedBy = glyph.getAttribute("aria-describedby");
    expect(describedBy ? document.getElementById(describedBy)?.textContent : null).toBe(described);
    if (over.status === "Error") expect(glyph.getAttribute("aria-label")).toBe("Error · needs attention (error)");
  });
});

describe("a row waiting for you", () => {
  it("is tinted, bold and amber, says so to a screen reader, and keeps only its branch on the phone line", () => {
    // (case, sessions, row options, waiting, bold, phone line, glyph hidden, amber title): an unread label is bold
    // and unread-coloured of its own. The row's status is its first live Session's, so a Waiting one behind a
    // Running one, or an unread fresh-Idle one while Idle decay keeps it live, cues the row but leaves the phone
    // line and glyph to the one shown. Error isn't live, nor is Idle with Idle decay off (the default), so there
    // the later Waiting one is the one shown.
    type Case = [
      string,
      Partial<SessionResponse>[],
      { unread?: boolean; idleDecayWindowMs?: number } | undefined,
      boolean,
      boolean,
      string,
      boolean,
      boolean,
    ];
    const waitingNext = { id: "s2", status: "Waiting" } as const;
    const cases: Case[] = [
      ["waiting", [{ status: "Waiting" }], undefined, true, true, "feat/cart", true, true],
      ["running", [{ status: "Running" }], undefined, false, false, "Running · feat/cart", false, false],
      ["in error", [{ status: "Error" }], undefined, false, false, "Needs attention (error) · feat/cart", false, false],
      [
        "unread idle",
        [{ status: "Idle", unread: true }],
        { unread: true },
        false,
        true,
        "Idle · feat/cart",
        false,
        false,
      ],
      [
        "running, then waiting",
        [{ status: "Running" }, waitingNext],
        undefined,
        true,
        true,
        "Needs your attention · feat/cart",
        false,
        true,
      ],
      ["in error, then waiting", [{ status: "Error" }, waitingNext], undefined, true, true, "feat/cart", true, true],
      [
        "snoozed waiting, then in error",
        [
          { status: "Waiting", snoozed_until: inMinutes(60) },
          { id: "s2", status: "Error" },
        ],
        undefined,
        false,
        false,
        "Waiting for you · feat/cart",
        false,
        true,
      ],
      [
        "unread fresh idle, then waiting, Idle decay off",
        [{ status: "Idle", unread: true, idle_entered_at: inMinutes(0) }, waitingNext],
        { unread: true },
        true,
        true,
        "feat/cart",
        true,
        true,
      ],
      [
        "unread fresh idle, then waiting, Idle decay on",
        [{ status: "Idle", unread: true, idle_entered_at: inMinutes(0) }, waitingNext],
        { unread: true, idleDecayWindowMs: 3_600_000 },
        true,
        true,
        "Idle · feat/cart",
        false,
        false,
      ],
    ];
    for (const [name, sessions, options, waiting, bold, line, glyphHidden, amber] of cases) {
      renderRow(makeWorkspace("w", sessions.map(makeSession), { branch: "feat/cart" }), options);
      const row = testId("sidebar-session-row")!;
      const title = row.querySelector(".truncate")!.parentElement!.className;
      expect(row.className.includes("bg-status-waiting/12"), name).toBe(waiting);
      expect(title.includes("font-semibold"), name).toBe(bold);
      expect(title.includes("text-status-waiting"), `${name}: amber title`).toBe(amber);
      expect(screen.queryByRole("link", { name: /, waiting for you/ }) !== null, name).toBe(waiting);
      expect(testId("sidebar-status-glyph")!.getAttribute("aria-hidden"), name).toBe(glyphHidden ? "true" : null);
      expect(testId("sidebar-row-status-line")!.textContent, name).toBe(line);
      cleanup();
    }
  });
});

describe("the row's ⋯", () => {
  const actions = () => testId("sidebar-row-actions") as HTMLButtonElement | null;
  const menuText = () => testId("sidebar-context-menu")?.textContent ?? null;
  const nextFrame = () => act(() => new Promise<void>((r) => requestAnimationFrame(() => r())));

  it("shows on desktop rows with a menu, always on the open row, named for the row", () => {
    // (case, session, row options, has ⋯, always visible)
    const cases: [string, Partial<SessionResponse>, Parameters<typeof renderRow>[1], boolean, boolean][] = [
      ["a row", {}, {}, true, false],
      ["the open row", {}, { isActive: true }, true, true],
      ["a compact row", {}, { compact: true }, false, false],
      ["a deleting row", { status: "Deleting" }, {}, false, false],
    ];
    for (const [name, over, options, has, always] of cases) {
      renderRow(ws(over), options);
      expect(actions() !== null, name).toBe(has);
      if (has) {
        const label = testId("sidebar-session-row")!.querySelector(".truncate")!.textContent;
        expect(actions()!.getAttribute("aria-label"), name).toBe(`Actions for ${label}`);
        expect(actions()!.className.includes("opacity-0"), name).toBe(!always);
      }
      cleanup();
    }
  });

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

  it("keeps Escape from the open actions to themselves, so it clears no file and closes no sheet", () => {
    const row = () => testId("sidebar-session-row")!;
    const firstAction = () => testId("sidebar-context-menu")!.querySelector<HTMLElement>("button:not([disabled])")!;
    // (where Escape is pressed, open the actions first, whether the app's Escape runs)
    const cases: [string, () => HTMLElement, boolean, boolean][] = [
      ["the ⋯", () => actions()!, true, false],
      ["the row", row, true, false],
      ["an action", firstAction, true, false],
      ["the row with the actions closed", row, false, true],
    ];
    for (const [name, target, open, reachesApp] of cases) {
      const onEscape = appEscape();
      renderRow(ws());
      if (open) fireEvent.click(actions()!, { detail: 1 });
      fireEvent.keyDown(target(), { key: "Escape" });
      expect(onEscape.mock.calls.length, name).toBe(reachesApp ? 1 : 0);
      expect(menuText(), name).toBeNull();
      cleanup();
    }
  });

  it("puts focus on the row when its menu closes after the ⋯ was hidden, as at phone width", async () => {
    renderRow(ws());
    const opener = actions()!;
    opener.focus();
    fireEvent.click(opener, { detail: 0 });
    await nextFrame();
    expect(testId("sidebar-context-menu")!.contains(document.activeElement)).toBe(true);
    opener.checkVisibility = () => false;
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(menuText()).toBeNull();
    expect(document.activeElement).toBe(testId("sidebar-session-row"));
  });

  it.each([
    ["Shift+F10", "row", { key: "F10", shiftKey: true }],
    ["the ContextMenu key", "row", { key: "ContextMenu" }],
    ["Shift+F10", "⋯", { key: "F10", shiftKey: true }],
    ["the ContextMenu key", "⋯", { key: "ContextMenu" }],
  ])("%s on a focused %s opens the menu; closing it puts focus back on it", async (_n, on, key) => {
    renderRow(ws());
    const opener = on === "row" ? testId("sidebar-session-row")! : actions()!;
    expect(opener.getAttribute("aria-keyshortcuts")).toBe("Shift+F10");
    opener.focus();
    expect(fireEvent.keyDown(opener, key)).toBe(false);
    expect(menuText()).not.toBeNull();
    await nextFrame();
    expect(testId("sidebar-context-menu")!.contains(document.activeElement)).toBe(true);
    expect(document.activeElement, "focus skips the phone-only close button").not.toBe(
      testId("sidebar-context-menu-close"),
    );
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(menuText()).toBeNull();
    expect(document.activeElement).toBe(opener);
  });
});
