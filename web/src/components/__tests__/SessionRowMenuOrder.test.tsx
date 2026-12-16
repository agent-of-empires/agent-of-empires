// @vitest-environment jsdom
// The Session menu's tiers (#5074): order and separators across row states, plus labels and hints.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { makeSession, makeWorkspace, openRowMenu, stubFetch } from "./fixtures";

beforeEach(() => stubFetch());
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

/** The menu's items in DOM order by test id, with "|" for each separator. */
function order() {
  const out: string[] = [];
  for (const el of screen
    .getByTestId("sidebar-context-menu")
    .querySelectorAll<HTMLElement>('[data-testid^="sidebar-context-menu-"], [role="separator"]')) {
    const id = el.dataset.testid?.replace("sidebar-context-menu-", "");
    if (id === undefined) out.push("|");
    else if (id.endsWith("-target") || id === "summary" || id === "close") continue;
    else {
      const token = id.startsWith("notify-") ? "notify" : id;
      if (out.at(-1) !== token) out.push(token);
    }
  }
  return out.join(" ");
}

const open = (sessions: Partial<SessionResponse>[], options: object = {}) =>
  openRowMenu(
    makeWorkspace(
      "w",
      sessions.map((s) => makeSession(s)),
    ),
    options,
  );

describe("Session menu tiers", () => {
  it("orders items by tier, with separators only between tiers that show something", () => {
    const quick = "pin archive snooze unread";
    const tail = "notify | delete";
    // More opens on the window entries, their own tier.
    const more = "more show-only own-window |";
    // (state, sessions, options, header line, order with More open)
    const cases: [string, Partial<SessionResponse>[], object, string, string][] = [
      [
        "idle",
        [{ status: "Idle" }],
        {},
        "Idle · Terminal view",
        `${quick} | rename | stop | ${more} switch-agent | edit-group edit-mcp-access add-project | ${tail}`,
      ],
      [
        "stopped",
        [{ status: "Stopped" }],
        {},
        "Stopped · Terminal view",
        `${quick} | rename | start | ${more} switch-agent | edit-group edit-mcp-access add-project | ${tail}`,
      ],
      // Recreate container sits last in More, after its own separator.
      [
        "sandboxed",
        [{ status: "Running", is_sandboxed: true }],
        {},
        "Running · Terminal view",
        `${quick} | rename | stop | ${more} switch-agent | edit-group edit-mcp-access add-project | recreate-container | ${tail}`,
      ],
      [
        "structured, can fork",
        [{ status: "Idle", view: "structured", acp_session_id: "x", acp_can_fork: true }],
        {},
        "Idle · Structured view",
        `${quick} | rename | stop switch-view | fork | ${more} summarize auto-name switch-agent switch-account mcp-servers | edit-group edit-mcp-access add-project | ${tail}`,
      ],
      [
        "structured in CityHall mode",
        [{ status: "Idle", view: "structured", acp_session_id: "x", acp_can_fork: true }],
        { canToggleMcp: false },
        "Idle · Structured view",
        `${quick} | rename | stop switch-view | fork | ${more} summarize auto-name switch-agent switch-account | edit-group edit-mcp-access add-project | ${tail}`,
      ],
      // Several Sessions: a count, and the targeted items keep their pickers.
      [
        "multi-Session",
        [
          { id: "a", status: "Idle" },
          { id: "b", status: "Running" },
        ],
        {},
        "2 Sessions",
        `${quick} | rename | stop | ${more} switch-agent | edit-group edit-mcp-access add-project | ${tail}`,
      ],
      // Read-only hides every write action and leaves no stray separator; the window entries stay.
      ["read-only", [{ status: "Idle" }], { readOnly: true }, "Idle · Terminal view", `${more} notify`],
      // Ignore and reclaim mutate, so read-only hides them even on a managed row.
      [
        "read-only managed",
        [{ status: "Idle", parent_session_id: "manager" }],
        { readOnly: true },
        "Idle · Terminal view",
        `${more} notify`,
      ],
    ];
    for (const [state, sessions, options, header, expected] of cases) {
      open(sessions, options);
      // `openRowMenu` expands More, so its items are part of the order.
      const more = screen.queryByTestId("sidebar-context-menu-more");
      if (more) expect(more.getAttribute("aria-expanded"), state).toBe("true");
      expect(screen.getByTestId("sidebar-context-menu-summary").textContent, state).toBe(header);
      expect(order(), state).toBe(expected);
      cleanup();
    }
  });

  it("leaves out the Session line for a row with no Session", () => {
    open([]);
    expect(screen.queryByTestId("sidebar-context-menu-summary")).toBeNull();
  });

  it("names the regrouped items, with second lines as their descriptions", () => {
    // (Session, [name, description] it offers)
    const cases: [Partial<SessionResponse>, [string, string?][]][] = [
      [
        { status: "Running", is_sandboxed: true },
        [["Recreate container", "Resets anything installed inside it"], ["Move to another group"], ["Move to Trash…"]],
      ],
      [{ status: "Stopped", has_managed_worktree: true }, [["Rename workdir"]]],
    ];
    for (const [session, items] of cases) {
      open([session]);
      for (const [name, description] of items) {
        expect(screen.getByRole("button", { name, ...(description ? { description } : {}) }), name).toBeTruthy();
      }
      for (const old of ["Edit group", "Edit workdir name", "Delete"]) {
        expect(screen.queryByRole("button", { name: old }), old).toBeNull();
      }
      cleanup();
    }
  });

  it("labels ignore and ownership by the selected session's state", () => {
    const cases: [Partial<SessionResponse>, string, string][] = [
      [{ status: "Idle", parent_session_id: "manager" }, "Ignore managed session", "Take ownership back"],
      [
        { status: "Idle", parent_session_id: "manager", ignored_at: "2025-01-01T00:00:00Z" },
        "Unignore session",
        "Take ownership back",
      ],
    ];
    for (const [session, ignoreLabel, reclaimLabel] of cases) {
      open([session]);
      expect(screen.getByRole("button", { name: ignoreLabel }), ignoreLabel).toBeTruthy();
      expect(screen.getByRole("button", { name: reclaimLabel }), reclaimLabel).toBeTruthy();
      cleanup();
    }
  });

  it("shows the Notify hint only when it isn't Default", () => {
    const flags = (on: boolean) => ({ notify_on_waiting: on, notify_on_idle: on, notify_on_error: on });
    // (notify flags, hint shown)
    const cases: [Partial<SessionResponse>, string | null][] = [
      [{}, null],
      [flags(false), "No notifications from this session"],
      [flags(true), "Notifies when waiting, idle, or on error"],
    ];
    for (const [over, hint] of cases) {
      open([{ status: "Idle", ...over }]);
      const text = screen.getByTestId("sidebar-context-menu").textContent ?? "";
      expect(text.includes("Follows your notification settings"), JSON.stringify(over)).toBe(false);
      if (hint) expect(text, JSON.stringify(over)).toContain(hint);
      cleanup();
    }
  });
});
