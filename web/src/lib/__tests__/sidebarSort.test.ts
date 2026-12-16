// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import type { SessionResponse, Workspace } from "../types";
import {
  compareWorkspacesByCustomOrder,
  compareWorkspacesByLastActivity,
  headerTimeMs,
  compareWorkspacesByName,
  compareWorkspacesByPluginSort,
  nextAttentionSessionId,
  sessionNeedsAttention,
  workspaceAttentionCount,
  workspaceIsPinned,
  workspaceIsSunk,
  workspaceTriageTier,
} from "../sidebarSort";
import type { PluginUiEntry } from "../api";
import { pluginAttentionSessionIds } from "../pluginUi";

function session(over: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id: "s1",
    title: "t",
    project_path: "/p",
    group_path: "/p",
    tool: "claude",
    status: "Idle",
    yolo_mode: false,
    lifecycle_generation: 0,
    created_at: "2025-01-01T00:00:00Z",
    last_accessed_at: null,
    idle_entered_at: null,
    last_error: null,
    branch: null,
    main_repo_path: null,
    is_sandboxed: false,
    has_managed_worktree: false,
    has_terminal: true,
    profile: "default",
    cleanup_defaults: { delete_worktree: false, delete_branch: false, delete_sandbox: false },
    remote_owner: null,
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
    claude_fullscreen: false,
    workspace_repos: [],
    ...over,
  };
}

function workspace(id: string, sessions: SessionResponse[]): Workspace {
  return {
    id,
    branch: null,
    projectPath: "/p",
    displayName: id,
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions,
  };
}

/** A single-session workspace whose session id is derived from `id`. */
const ws1 = (id: string, over: Partial<SessionResponse> = {}) => workspace(id, [session({ id: `${id}-s`, ...over })]);

const TS = "2025-06-01T00:00:00Z";
const archived = { archived_at: TS };
const snoozed = { snoozed_until: "2099-01-01T00:00:00Z" };
const ignored = { ignored_at: TS };
const ids = (list: Workspace[]) => list.map((w) => w.id);

describe("triage", () => {
  it.each<[string, Partial<SessionResponse>[], { pinned: boolean; sunk: boolean; tier: number }]>([
    ["live", [{}], { pinned: false, sunk: false, tier: 1 }],
    ["one pinned session", [{}, { id: "s2", pinned_at: TS }], { pinned: true, sunk: false, tier: 0 }],
    ["pinned beside archived", [{ pinned_at: TS }, { id: "s2", ...archived }], { pinned: true, sunk: false, tier: 0 }],
    ["archived and snoozed", [archived, { id: "s2", ...snoozed }], { pinned: false, sunk: true, tier: 2 }],
    ["ignored", [ignored], { pinned: false, sunk: false, tier: 1 }],
    ["one live beside archived", [archived, { id: "s2" }], { pinned: false, sunk: false, tier: 1 }],
    ["one live beside ignored", [ignored, { id: "s2" }], { pinned: false, sunk: false, tier: 1 }],
    ["empty", [], { pinned: false, sunk: false, tier: 1 }],
  ])("%s workspace", (_name, sessions, { pinned, sunk, tier }) => {
    const ws = workspace("w", sessions.map(session));
    expect(workspaceIsPinned(ws)).toBe(pinned);
    expect(workspaceIsSunk(ws)).toBe(sunk);
    expect(workspaceTriageTier(ws)).toBe(tier);
  });
});

describe("Name sort", () => {
  const titled = (id: string, title: string, over: Partial<SessionResponse> = {}) => ws1(id, { title, ...over });
  it.each<[string, Workspace[], string[]]>([
    ["A to Z ignoring case", [titled("1", "beta"), titled("2", "Alpha"), titled("3", "gamma")], ["2", "1", "3"]],
    ["id when titles tie", [titled("b", "same"), titled("a", "Same")], ["a", "b"]],
    [
      "pinned first, sunk last",
      [titled("z", "zeta", { pinned_at: TS }), titled("a", "alpha", archived), titled("m", "mu")],
      ["z", "m", "a"],
    ],
  ])("orders %s", (_name, list, expected) => {
    expect(ids([...list].sort(compareWorkspacesByName))).toEqual(expected);
  });
});

describe("Last activity sort", () => {
  it("puts a waiting session above a running one above idle ones, however old, and headers follow", () => {
    const running = workspace("running", [session({ id: "r", created_at: "2024-01-01T00:00:00Z", status: "Running" })]);
    const used = workspace("used", [
      session({ id: "u", created_at: "2025-01-01T00:00:00Z", last_accessed_at: "2025-03-01T00:00:00Z" }),
    ]);
    const running2 = workspace("running2", [
      session({ id: "r2", created_at: "2024-06-01T00:00:00Z", status: "Running" }),
    ]);
    const waiting = workspace("waiting", [session({ id: "w", created_at: "2023-01-01T00:00:00Z", status: "Waiting" })]);
    expect(ids([used, running, waiting, running2].sort(compareWorkspacesByLastActivity))).toEqual([
      "waiting",
      "running2",
      "running",
      "used",
    ]);

    const idle = session({ id: "i", created_at: "2025-05-01T00:00:00Z" });
    const busy = session({ id: "b", created_at: "2024-01-01T00:00:00Z", status: "Running" });
    expect(headerTimeMs([busy], "last_activity")).toBeGreaterThan(headerTimeMs([idle], "last_activity"));
    expect(headerTimeMs([busy], "newest")).toBeLessThan(headerTimeMs([idle], "newest"));
  });
});

describe("Custom sort", () => {
  it("follows the shared order, with workspaces it does not list yet on top, newest first", () => {
    const list = [
      ws1("ranked-b"),
      ws1("ranked-a"),
      ws1("new-old", { created_at: "2025-01-01T00:00:00Z" }),
      ws1("new-new", { created_at: "2025-09-01T00:00:00Z" }),
      ws1("pinned", { pinned_at: TS }),
    ];
    const compare = compareWorkspacesByCustomOrder(["ranked-a", "pinned", "ranked-b"]);
    expect(ids([...list].sort(compare))).toEqual(["pinned", "new-new", "new-old", "ranked-a", "ranked-b"]);
  });
});

describe("plugin sort (#2401)", () => {
  const wsA = workspace("a", [session({ id: "a1" }), session({ id: "a2" })]);
  const wsB = ws1("b");
  const values = new Map([
    ["a1", 30],
    ["a2", 10],
    ["b-s", 50],
  ]);

  it.each<[string, Workspace[], "asc" | "desc", string[]]>([
    ["asc", [wsB, wsA], "asc", ["a", "b"]],
    ["desc", [wsA, wsB], "desc", ["b", "a"]],
    ["unvalued sinks", [ws1("c"), wsA, wsB], "desc", ["b", "a", "c"]],
    ["tier before value", [ws1("b", archived), wsA], "desc", ["a", "b"]],
  ])("orders %s", (_name, list, direction, expected) => {
    expect(ids([...list].sort(compareWorkspacesByPluginSort({ direction, values })))).toEqual(expected);
  });
});

describe("attention badges and jump", () => {
  it.each<[Partial<SessionResponse>, boolean]>([
    [{ status: "Waiting" }, true],
    [{ status: "Error" }, true],
    [{ status: "Running", urgent: true }, true],
    [{ status: "Idle" }, false],
    [{ status: "Running" }, false],
    [{ status: "Waiting", ...archived }, false],
    [{ status: "Error", snoozed_until: "2025-01-01T00:00:00Z" }, false],
    [{ status: "Running", urgent: true, trashed_at: TS }, false],
    [{ status: "Idle", unread: true }, true],
    [{ status: "Idle", unread: true, ...archived }, false],
  ])("sessionNeedsAttention(%o) is %s with the unread indicator on", (over, expected) => {
    expect(sessionNeedsAttention(session(over), undefined, true)).toBe(expected);
  });

  it.each<[string[], string | null, string | null]>([
    [[], "a", null],
    [["b", "d"], "b", "d"],
    [["a", "c"], "c", "a"],
    [["d"], "b", "d"],
    [["c", "d"], null, "c"],
    [["c"], "zzz", "c"],
    [["b"], "b", "b"],
  ])("nextAttentionSessionId(%o, active=%s) is %s", (attention, active, expected) => {
    expect(nextAttentionSessionId(["a", "b", "c", "d"], new Set(attention), active)).toBe(expected);
  });
});

describe("plugin tone attention (#4446)", () => {
  const entry = (sessionId: string | undefined, tone: unknown, slot: PluginUiEntry["slot"] = "row-column") =>
    ({
      plugin_id: "gh",
      slot,
      id: "pr",
      session_id: sessionId,
      payload: tone === undefined ? { text: "PR" } : { text: "PR", tone },
    }) as PluginUiEntry;
  const attentionOf = (...entries: PluginUiEntry[]) => pluginAttentionSessionIds(entries);

  it("counts toned sessions in the workspace badge, skipping sunk and trashed ones", () => {
    const sessions = [
      session({ id: "a" }),
      session({ id: "b", status: "Running" }),
      session({ id: "c", ...archived }),
      session({ id: "d" }),
      session({ id: "e", trashed_at: TS }),
    ];
    const attention = attentionOf(
      entry("a", "danger"),
      entry("b", "warn"),
      entry("c", "danger"),
      entry("d", "info"),
      entry("e", "danger"),
    );
    expect(workspaceAttentionCount(workspace("w", sessions), attention)).toBe(2);
    expect(workspaceAttentionCount(workspace("w", sessions))).toBe(0);
  });
});
