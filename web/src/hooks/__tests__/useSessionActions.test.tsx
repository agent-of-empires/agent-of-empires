// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useSessionActions } from "../app/useSessionActions";
import { startSession, stopSession } from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import { sessionResponse } from "../../../tests/helpers/sessions";

vi.mock("../../lib/api", () => ({ startSession: vi.fn(), stopSession: vi.fn() }));

const error = vi.fn();
const info = vi.fn();
const row = sessionResponse({ id: "a", title: "alpha" });

beforeEach(() => {
  vi.resetAllMocks();
  toastBus.handler = { error, info } as unknown as typeof toastBus.handler;
});
afterEach(() => {
  toastBus.handler = null;
});

function setup() {
  const deps = { sessions: [row], setSessionStatus: vi.fn() };
  return { deps, hook: renderHook(() => useSessionActions(deps)) };
}

describe("useSessionActions", () => {
  it.each([
    ["success", row, "Stopped", info, "Session stopped"],
    ["failure", null, "Error", error, "Failed to stop session"],
  ] as const)("reports a confirmed stop's %s", async (_name, answer, status, toast, message) => {
    vi.mocked(stopSession).mockResolvedValue(answer);
    const { deps, hook } = setup();
    act(() => hook.result.current.requestStop("a"));
    await act(() => hook.result.current.confirmStop());
    expect(deps.setSessionStatus).toHaveBeenLastCalledWith("a", status);
    expect(toast).toHaveBeenCalledWith(message);
    expect(hook.result.current.stoppingSession).toBeNull();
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
});
