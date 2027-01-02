// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useSessionActions } from "../app/useSessionActions";
import { startSession, stopSessionWithReceipt } from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import { sessionResponse } from "../../../tests/helpers/sessions";

vi.mock("../../lib/api", () => ({ startSession: vi.fn(), stopSessionWithReceipt: vi.fn() }));

const error = vi.fn();
const info = vi.fn();
const row = sessionResponse({ id: "a", title: "alpha", view: "structured" });
const attempt = { id: 1, sessionId: "a", finish: vi.fn(), getReply: vi.fn(), subscribe: vi.fn() };
const mutation = { session: row, cursor: { epoch: "e", revision: 1n } };

beforeEach(() => {
  vi.resetAllMocks();
  toastBus.handler = { error, info } as unknown as typeof toastBus.handler;
});
afterEach(() => {
  toastBus.handler = null;
});

function setup(session = row) {
  const deps = {
    sessions: [session],
    setSessionStatus: vi.fn(),
    beginStopAttempt: vi.fn(() => attempt),
    completeStopAttempt: vi.fn(),
    refuseStopAttempt: vi.fn(),
    refreshSessions: vi.fn(),
  };
  return { deps, hook: renderHook(() => useSessionActions(deps)) };
}

describe("useSessionActions", () => {
  it.each([
    ["success", { session: row, mutation }, "Stopped", info, "Session stopped"],
    ["refusal", { refused: true }, "Error", error, "Failed to stop session"],
    ["unknown result", null, "Error", error, "Failed to stop session"],
  ] as const)("reports a confirmed stop's %s", async (name, answer, status, toast, message) => {
    vi.mocked(stopSessionWithReceipt).mockResolvedValue(answer);
    const { deps, hook } = setup();
    act(() => hook.result.current.requestStop("a"));
    await act(() => hook.result.current.confirmStop());
    expect(deps.setSessionStatus).toHaveBeenLastCalledWith("a", status);
    expect(toast).toHaveBeenCalledWith(message);
    expect(hook.result.current.stoppingSession).toBeNull();
    expect(deps.refreshSessions).toHaveBeenCalledOnce();
    if (name === "success") {
      expect(deps.completeStopAttempt).toHaveBeenCalledExactlyOnceWith("a", attempt, mutation);
    } else {
      expect(deps.completeStopAttempt).not.toHaveBeenCalled();
    }
    if (name === "refusal") {
      expect(deps.refuseStopAttempt).toHaveBeenCalledExactlyOnceWith("a", attempt);
    } else {
      expect(deps.refuseStopAttempt).not.toHaveBeenCalled();
    }
  });

  it.each([
    ["success", { ok: true, session: row }, "Starting", info, "Session started"],
    ["refusal", { ok: false, refused: true, message: "It is archived" }, "Stopped", error, "It is archived"],
    ["failure", { ok: false, refused: false }, "Error", error, "Failed to start session"],
  ] as const)("reports a start's %s", async (_name, answer, status, toast, message) => {
    vi.mocked(startSession).mockResolvedValue(answer);
    const { deps, hook } = setup();
    await act(() => hook.result.current.start("a"));
    expect(deps.setSessionStatus).toHaveBeenLastCalledWith("a", status);
    expect(toast).toHaveBeenCalledWith(message);
  });

  it("leaves a dormant Session's status alone when its start is refused", async () => {
    vi.mocked(startSession).mockResolvedValue({ ok: false, refused: true, message: "The session is busy." });
    const { deps, hook } = setup({ ...row, dormant: true });
    await act(() => hook.result.current.start("a"));
    expect(deps.setSessionStatus).not.toHaveBeenCalled();
    expect(error).toHaveBeenCalledWith("The session is busy.");
  });
});
