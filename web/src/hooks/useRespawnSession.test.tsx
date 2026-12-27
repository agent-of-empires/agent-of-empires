// @vitest-environment jsdom

import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useRespawnSession } from "./useRespawnSession";

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, status: 200, text: () => Promise.resolve("") }));
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("useRespawnSession request", () => {
  it.each([
    ["a plain respawn to /acp/spawn", undefined, "/api/sessions/s1/acp/spawn"],
    ["a restart to /acp/restart", { restart: true }, "/api/sessions/s1/acp/restart"],
  ])("posts %s", async (_label, options, path) => {
    const { result } = renderHook(() => useRespawnSession("s1", null, options));
    await act(async () => {
      await result.current.respawn();
    });
    const [url, init] = vi.mocked(fetch).mock.calls[0]!;
    expect(url).toBe(path);
    expect(JSON.parse(String(init?.body))).toEqual({});
  });
});

describe("useRespawnSession recovery refusals", () => {
  const unknown = "Could not confirm the agent restarted. Check the session before trying again.";

  it.each([
    [409, "sandbox_required", "This server only runs agents in a sandbox. Create a session with the sandbox enabled."],
    [503, "worker_capacity_full", "Too many agents are running. Stop another session, then try again."],
    [
      403,
      "agent_not_allowed",
      'This server does not allow the agent "claude". Switch to another agent, or ask the person who runs the server to allow it.',
    ],
    [503, "registry_busy", "The session is busy. Try again in a moment."],
  ])("shows the daemon's %s %s message", async (status, error, message) => {
    vi.mocked(fetch).mockResolvedValue(new Response(JSON.stringify({ error, message }), { status }));
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: "recovery" }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.error).toBe(message);
  });

  it.each([
    ["worker_not_stopped: internal details", "The previous agent has not finished stopping. Try again shortly."],
    ["restart_in_progress: internal details", "An agent restart is already in progress. Wait for it to finish."],
    ["switch_in_progress: internal details", "An agent switch is already in progress. Wait for it to finish."],
    ["purge_in_progress: internal details", "This session is being permanently deleted. The agent cannot restart."],
    ["spawn_cancelled: internal details", "A stop request cancelled the agent restart."],
    ["restart_in_progress_extra: internal details", unknown],
    [JSON.stringify({ error: "unknown", message: "worker_not_stopped: internal details" }), unknown],
    ["worker_not_ready: replacement worker is no longer running", unknown],
  ])("shows a safe recovery message for %s", async (body, message) => {
    vi.mocked(fetch).mockResolvedValue(new Response(body, { status: 409 }));
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: "recovery" }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.error).toBe(message);
  });

  it("shows uncertainty after a network failure", async () => {
    vi.mocked(fetch).mockRejectedValue(new Error("network details"));
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: "recovery" }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.error).toBe(unknown);
  });
});
