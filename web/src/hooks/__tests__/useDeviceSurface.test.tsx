// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";

const surfaces = vi.fn();
vi.mock("../../lib/api", () => ({
  fetchSessionSurfaces: (id: string, signal?: AbortSignal) => surfaces(id, signal),
}));

import { useDeviceSurface } from "../useSessionSurfaces";
import type { SessionResponse } from "../../lib/types";

const pane = { id: "pane-1", view: "terminal", tool: "claude" } as SessionResponse;

const paneWithFeed = {
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: { transcript: "plugin", prompt: "none", plan: "none", approvals: "none", keys: false },
};

describe("useDeviceSurface", () => {
  beforeEach(() => {
    surfaces.mockReset();
    localStorage.clear();
    localStorage.setItem("aoe-web-surface-preference", "structured");
  });

  it("falls back to the runtime's surface while a failed read retries, then draws cards", async () => {
    surfaces.mockResolvedValueOnce(null).mockResolvedValueOnce(paneWithFeed);
    const { result } = renderHook(() => useDeviceSurface(pane));
    // The preference says cards, but nothing has said this pane serves them, so the terminal
    // is what it actually draws rather than a feed-only panel with nothing behind it.
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));

    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(2), { timeout: 3000 });
    await waitFor(() => expect(result.current.surface).toBe("structured"), { timeout: 3000 });
    expect(result.current.canChoose).toBe(true);
  });

  it("re-reads when the Session's agent changes", async () => {
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect(result.current.canChoose).toBe(true));
    const firstReads = surfaces.mock.calls.length;

    rerender({ session: { ...pane, tool: "omp" } as SessionResponse });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(firstReads));
  });

  it("remembers a pane it drew as cards for the stack's keep-alive", async () => {
    surfaces.mockResolvedValue(paneWithFeed);
    const { result } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    act(() => {});
    expect([...result.current.cardSessions]).toEqual([pane.id]);
  });
});
