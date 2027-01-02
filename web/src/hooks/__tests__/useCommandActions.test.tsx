// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useCommandActions, buildConversationActions } from "../useCommandActions";
import type { SessionResponse } from "../../lib/types";
import { publishLivePane, type LivePaneControl } from "../../lib/liveControl";

type Args = Parameters<typeof useCommandActions>[0];

const actionsFor = (over: Partial<Args> = {}) => renderHook(() => useCommandActions(baseArgs(over))).result.current;
const find = (actions: ReturnType<typeof useCommandActions>, id: string) => actions.find((a) => a.id === id);

function baseArgs(overrides: Partial<Args> = {}): Args {
  return {
    sessions: [] as SessionResponse[],
    activeSessionId: null,
    activeSession: null,
    loginRequired: false,
    hasActiveSession: false,
    readOnly: false,
    onNewSession: vi.fn(),
    onNewScratch: vi.fn(),
    onSelectSession: vi.fn(),
    onSessionStateAction: vi.fn(),
    onToggleDiff: vi.fn(),
    onOpenSettings: vi.fn(),
    onOpenHelp: vi.fn(),
    onOpenAbout: vi.fn(),
    onGoDashboard: vi.fn(),
    onToggleSidebar: vi.fn(),
    onLogout: vi.fn(),
    focusMode: false,
    onEnterFocusMode: vi.fn(),
    onOpenFocusWindow: vi.fn(),
    onExitFocusMode: vi.fn(),
    ...overrides,
  };
}

describe("useCommandActions focus mode", () => {
  const sessions = ["a", "b"].map((id) => ({ id, title: id, project_path: `/tmp/${id}` })) as SessionResponse[];
  const SWITCHING = [
    "action:new-session",
    "action:new-scratch-session",
    "action:go-dashboard",
    "action:toggle-sidebar",
    "session:b",
  ];

  it("offers the session alone in this window and in its own window as separate commands, beside switching", () => {
    const onEnterFocusMode = vi.fn();
    const onOpenFocusWindow = vi.fn();
    const actions = actionsFor({
      sessions,
      activeSessionId: "a",
      onEnterFocusMode,
      onOpenFocusWindow,
    });
    expect(actions.map((a) => a.id)).toEqual(expect.arrayContaining(SWITCHING));
    expect(find(actions, "action:exit-focus-mode")).toBeUndefined();

    const enter = find(actions, "action:enter-focus-mode")!;
    expect(enter.title).toBe("Show only this Session");
    enter.perform();
    expect(onEnterFocusMode).toHaveBeenCalledWith("a");
    expect(onOpenFocusWindow).not.toHaveBeenCalled();

    const open = find(actions, "action:open-focus-window")!;
    expect(open.title).toBe("Open in its own window");
    // The former names still find them.
    expect(open.keywords).toEqual(expect.arrayContaining(["focus", "pop out"]));
    open.perform();
    expect(onOpenFocusWindow).toHaveBeenCalledWith("a");
    expect(onEnterFocusMode).toHaveBeenCalledTimes(1);
  });

  it("drops every switching command in a focus window and offers to exit", () => {
    const onExitFocusMode = vi.fn();
    const actions = actionsFor({
      sessions,
      activeSessionId: "a",
      focusMode: true,
      onExitFocusMode,
    });
    const ids = actions.map((a) => a.id);
    for (const id of SWITCHING) expect(ids).not.toContain(id);
    expect(ids).not.toContain("action:enter-focus-mode");
    expect(ids).not.toContain("action:open-focus-window");
    const exit = find(actions, "action:exit-focus-mode")!;
    expect(exit.title).toBe("Show all Sessions");
    exit.perform();
    expect(onExitFocusMode).toHaveBeenCalledTimes(1);
  });
});

describe("useCommandActions creation commands", () => {
  it("hides both creation commands in read-only mode", () => {
    const ids = actionsFor({ readOnly: true }).map((a) => a.id);
    expect(ids).not.toContain("action:new-session");
    expect(ids).not.toContain("action:new-scratch-session");
  });
});

describe("buildConversationActions", () => {
  const hit = (over: Partial<import("../../lib/api").ConversationSearchHit> = {}) => ({
    session_id: "s1",
    seq: 1,
    kind: "agent",
    snippet: "matched text",
    match_count: 1,
    ...over,
  });
  const session = (over: Partial<SessionResponse> = {}) =>
    ({ id: "s1", title: "My Session", status: "idle", created_at: "2026-01-01T00:00:00Z", ...over }) as SessionResponse;

  it("maps a hit to Conversations row data carrying its session id", () => {
    const actions = buildConversationActions(
      [hit({ match_count: 2 })],
      [session({ archived_at: "2026-01-02T00:00:00Z" })],
      null,
    );
    expect(actions).toHaveLength(1);
    expect(actions[0]).toMatchObject({
      id: "conversation:s1",
      sessionId: "s1",
      title: "My Session",
      group: "Conversations",
      detail: "matched text",
      meta: "2 matches",
      state: { text: "Archived" },
    });
  });
});

describe("useCommandActions: active-session triage toggles", () => {
  const active = (over: Partial<SessionResponse> = {}) =>
    ({ id: "act", title: "Alpha", status: "idle", created_at: "2026-01-01T00:00:00Z", ...over }) as SessionResponse;
  const stateIds = (over: Partial<SessionResponse>, args: Partial<Args> = {}) =>
    actionsFor({ activeSession: active(over), hasActiveSession: true, ...args })
      .map((a) => a.id)
      .filter((id) => id.startsWith("session-state:"));

  it("titles toggles and routes perform to onSessionStateAction", () => {
    const onSessionStateAction = vi.fn();
    const actions = actionsFor({ activeSession: active(), hasActiveSession: true, onSessionStateAction });
    expect(find(actions, "session-state:pin:act")).toMatchObject({ title: "Pin Alpha", group: "Actions" });
    find(actions, "session-state:archive:act")!.perform();
    expect(onSessionStateAction).toHaveBeenCalledWith("act", "archive");
    const trashed = actionsFor({ activeSession: active({ trashed_at: "t" }), hasActiveSession: true });
    expect(find(trashed, "session-state:untrash:act")?.title).toBe("Untrash Alpha");
  });

  it("omits the toggles in read-only mode", () => {
    expect(stateIds({}, { readOnly: true })).toEqual([]);
  });
});

describe("useCommandActions Take control", () => {
  const pane = (over: Partial<LivePaneControl>): LivePaneControl => ({
    sessionId: "a",
    surface: "agent",
    terminalIndex: 0,
    viewOnly: true,
    claim: vi.fn(),
    slow: null,
    ...over,
  });
  afterEach(() => {
    for (const key of ["a:agent:0", "a:paired-host:0", "b:agent:0"]) publishLivePane(key, null);
  });

  it("is offered only while the active Session has a view-only pane, and claims the agent pane first", () => {
    expect(find(actionsFor({ activeSessionId: "a" }), "action:take-control")).toBeUndefined();

    const paired = pane({ surface: "paired-host" });
    const agent = pane({});
    publishLivePane("a:paired-host:0", paired);
    publishLivePane("a:agent:0", agent);
    publishLivePane("b:agent:0", pane({ sessionId: "b" }));
    find(actionsFor({ activeSessionId: "a" }), "action:take-control")!.perform();
    expect(agent.claim).toHaveBeenCalledTimes(1);
    expect(paired.claim).not.toHaveBeenCalled();

    publishLivePane("a:agent:0", pane({ viewOnly: false }));
    publishLivePane("a:paired-host:0", pane({ surface: "paired-host", viewOnly: false }));
    expect(find(actionsFor({ activeSessionId: "a" }), "action:take-control")).toBeUndefined();
  });
});

describe("useCommandActions device surface", () => {
  const choose = vi.fn();

  it("offers the device's own default, not a choice for one Session", () => {
    // The stored preference applies to every Session this browser draws, so neither label may
    // read as a setting for the Session that is open.
    const cards = find(actionsFor({ deviceSurface: { surface: "terminal", choose } }), "action:choose-device-surface")!;
    expect(cards.title).toBe("Default this device to structured view");
    expect(cards.subtitle).toBe("every Session on this browser");
    cards.perform();
    expect(choose).toHaveBeenCalledWith("structured");

    const terminal = find(
      actionsFor({ deviceSurface: { surface: "structured", choose } }),
      "action:choose-device-surface",
    )!;
    expect(terminal.title).toBe("Default this device to terminal");
    terminal.perform();
    expect(choose).toHaveBeenCalledWith("terminal");
  });
});

describe("useCommandActions current session", () => {
  it("lists the active Session with a current label only when included, and keeps its conversation hit", () => {
    const onSelectSession = vi.fn();
    const sessions = [
      {
        id: "a",
        title: "Alpha",
        project_path: "/tmp/repo",
        branch: "main",
        tool: "claude",
        status: "idle",
        created_at: "2026-01-01T00:00:00Z",
      },
      { id: "b", title: "Beta", project_path: "/tmp/other", status: "idle", created_at: "2026-01-01T00:00:00Z" },
    ] as SessionResponse[];

    expect(
      find(actionsFor({ sessions, activeSessionId: "a", includeCurrentSession: false }), "session:a"),
    ).toBeUndefined();

    const current = find(
      actionsFor({ sessions, activeSessionId: "a", includeCurrentSession: true, onSelectSession }),
      "session:a",
    );
    expect(current?.subtitle).toBe("current · repo · main · claude");
    current!.perform();
    expect(onSelectSession).toHaveBeenCalledWith("a");

    const conv = buildConversationActions(
      [{ session_id: "a", seq: 1, kind: "agent", snippet: "match", match_count: 1 }],
      sessions,
      "a",
    );
    expect(conv).toHaveLength(1);
    expect(conv[0]).toMatchObject({ id: "conversation:a", sessionId: "a", subtitle: "current" });
  });
});
