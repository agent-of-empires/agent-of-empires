// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { EMPTY_OPTIMISTIC } from "../../lib/sidebarOptimistic";
import { resolveActionTargets } from "../sidebar/sessionActionTargets";
import { makeSession, makeWorkspace, openRowMenu, stubFetch } from "./fixtures";

const sibling = (id: string, over: Partial<SessionResponse> = {}) => makeSession({ id, title: `title ${id}`, ...over });
const structured = { view: "structured", acp_session_id: "acp", acp_can_fork: true } as const;
const ids = (list: SessionResponse[]) => list.map((s) => s.id);
const click = (id: string) => fireEvent.click(screen.getByTestId(id));

beforeEach(() => {
  stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("resolveActionTargets", () => {
  it("picks eligible siblings per action in row order", () => {
    const sessions = [
      sibling("stopped", { status: "Stopped" }),
      sibling("running", { status: "Running" }),
      sibling("archived", { status: "Stopped", archived_at: "2026-01-01T00:00:00Z" }),
      sibling("trashed", { status: "Stopped", trashed_at: "2026-01-01T00:00:00Z" }),
      sibling("creating", { status: "Creating" }),
      sibling("acp", { ...structured, acp_can_fork: false }),
      sibling("fork", structured),
      sibling("capable", { view: "terminal", acp_capable: true }),
      sibling("hidden", { view: "terminal", acp_capable: true, structured_view_off: true }),
      sibling("boxed", { status: "Running", is_sandboxed: true }),
      sibling("boxed-archived", { status: "Stopped", is_sandboxed: true, archived_at: "2026-01-01T00:00:00Z" }),
      sibling("boxed-creating", { status: "Creating", is_sandboxed: true }),
      sibling("boxed-trashed", { status: "Stopped", is_sandboxed: true, trashed_at: "2026-01-01T00:00:00Z" }),
    ];
    const t = resolveActionTargets(sessions, EMPTY_OPTIMISTIC);
    expect(ids(t.stop)).toEqual(["running", "acp", "fork", "capable", "hidden", "boxed"]);
    expect(ids(t.recreateContainer)).toEqual(["boxed"]);
    expect(ids(t.start)).toEqual(["stopped"]);
    expect(ids(t.fork)).toEqual(["fork"]);
    expect(ids(t.summarize)).toEqual(["acp", "fork"]);
    expect(ids(t.switchView)).toEqual(["acp", "fork", "capable"]);
  });

  it("gives a session Start, Restart or neither by its state", () => {
    const at = "2026-01-01T00:00:00Z";
    const live = ["Running", "Waiting", "Idle", "Starting", "Error", "Unknown"] as const;
    const t = resolveActionTargets(
      [
        ...live.map((status) => sibling(status, { status })),
        sibling("Stopped", { status: "Stopped" }),
        sibling("dormant", { dormant: true }),
        sibling("dormant-error", { status: "Error", dormant: true }),
        sibling("Creating", { status: "Creating" }),
        sibling("Deleting", { status: "Deleting" }),
        sibling("archived", { archived_at: at }),
        sibling("dormant-archived", { dormant: true, archived_at: at }),
        sibling("trashed", { trashed_at: at }),
        sibling("dormant-trashed", { dormant: true, trashed_at: at }),
      ],
      EMPTY_OPTIMISTIC,
    );
    expect({ start: ids(t.start), restart: t.restart && ids(t.restart) }).toEqual({
      start: ["Stopped", "dormant", "dormant-error"],
      restart: [...live],
    });
  });
});

describe("shared-worktree row session actions (#3387)", () => {
  it("offers Restart to the live sibling and Start to the dormant one, given a handler and write access", () => {
    const onStart = vi.fn();
    const onRestart = vi.fn();
    const ws = makeWorkspace("w", [sibling("asleep", { dormant: true }), sibling("live", { status: "Running" })]);
    const reopen = (options: Parameters<typeof openRowMenu>[1]) => {
      cleanup();
      openRowMenu(ws, options);
    };
    const restart = () => screen.queryByTestId("sidebar-context-menu-restart");
    openRowMenu(ws, { onStart, onRestart });
    expect(restart()).not.toBeNull();
    fireEvent.click(restart()!);
    expect(onRestart).toHaveBeenCalledWith("live");
    reopen({ onStart, onRestart });
    click("sidebar-context-menu-start");
    expect(onStart).toHaveBeenCalledWith("asleep");
    reopen({ onStart });
    expect(restart()).toBeNull();
    reopen({ onStart, onRestart, readOnly: true });
    expect(restart()).toBeNull();
    expect(screen.queryByTestId("sidebar-context-menu-start")).toBeNull();
  });

  it("Stop and Start act on the sibling that qualifies, not sessions[0]", () => {
    const onStop = vi.fn();
    const onStart = vi.fn();
    openRowMenu(makeWorkspace("w", [sibling("s1", { status: "Stopped" }), sibling("s2", { status: "Running" })]), {
      onStop,
      onStart,
    });
    expect(screen.queryByTestId("sidebar-context-menu-stop-target")).toBeNull();
    click("sidebar-context-menu-stop");
    expect(onStop).toHaveBeenCalledWith("s2");
  });

  it("asks which sibling when several qualify, and acts on the chosen one only", () => {
    const onStop = vi.fn();
    openRowMenu(
      makeWorkspace("w", [
        sibling("s1", { status: "Running" }),
        sibling("s2", { status: "Waiting" }),
        sibling("s3", { status: "Stopped" }),
      ]),
      { onStop },
    );
    click("sidebar-context-menu-stop");
    expect(onStop).not.toHaveBeenCalled();
    const rows = screen.getAllByTestId("sidebar-context-menu-stop-target");
    expect(rows.map((r) => r.textContent)).toEqual(["title s1Running", "title s2Waiting"]);
    fireEvent.click(rows[1]!);
    expect(onStop).toHaveBeenCalledTimes(1);
    expect(onStop).toHaveBeenCalledWith("s2");
  });

  it("tells apart siblings with the same title and status by id, and acts on the chosen one", () => {
    const onStop = vi.fn();
    openRowMenu(
      makeWorkspace("w", [
        sibling("aaaaaaaa-1", { title: "feature/auth", status: "Running" }),
        sibling("bbbbbbbb-2", { title: "feature/auth", status: "Running" }),
        sibling("cccccccc-3", { title: "other", status: "Running" }),
      ]),
      { onStop },
    );
    click("sidebar-context-menu-stop");
    const rows = screen.getAllByTestId("sidebar-context-menu-stop-target");
    expect(rows.map((r) => r.textContent)).toEqual([
      "feature/authRunning #aaaaaaaa",
      "feature/authRunning #bbbbbbbb",
      "otherRunning",
    ]);
    fireEvent.click(rows[1]!);
    expect(onStop).toHaveBeenCalledWith("bbbbbbbb-2");
  });
});
