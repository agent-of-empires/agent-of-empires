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

describe("useRespawnSession typed conflicts", () => {
  it.each([
    [409, "restart_in_progress: worker is restarting", ["restart_in_progress"], true],
    [409, "changed detail", ["restart_in_progress"], true],
    [409, "restart_in_progress: agent text", [], false],
    [409, JSON.stringify({ error: "restart_in_progress", message: "agent text" }), [], false],
    [409, JSON.stringify({ error: "spawn_cancelled", message: "agent text" }), [], false],
    [409, "restart_in_progress: misleading detail", ["spawn_cancelled"], false],
    [409, "restart_in_progress: duplicated", ["restart_in_progress", "restart_in_progress"], false],
    [500, "restart_in_progress: failure", ["restart_in_progress"], false],
  ] as const)("joins only an ordinary restart's typed 409 (%i, %s)", async (status, body, codes, joined) => {
    const headers = new Headers();
    for (const code of codes) headers.append("AoE-Error-Code", code);
    vi.mocked(fetch).mockResolvedValue(new Response(body, { status, headers }));
    const failed = vi.fn();
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: true, onFailed: failed }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(joined);
    });
    expect(result.current.state).toBe(joined ? "ok" : "failed");
    if (joined) expect(failed).not.toHaveBeenCalled();
    else {
      expect(failed).toHaveBeenCalledTimes(1);
      expect(failed.mock.calls[0]?.[0]).toBe(status);
      expect(failed.mock.calls[0]?.[3] === "spawn_cancelled").toBe(
        status === 409 && headers.get("AoE-Error-Code") === "spawn_cancelled",
      );
    }
  });

  it("keeps the body detail and its display code separate from the typed header", async () => {
    vi.mocked(fetch).mockResolvedValue(
      new Response(JSON.stringify({ error: "untrusted_body", message: "restart_in_progress: agent text" }), {
        status: 409,
        headers: { "AoE-Error-Code": "spawn_cancelled" },
      }),
    );
    const failed = vi.fn();
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: true, onFailed: failed }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.detail).toBe("restart_in_progress: agent text");
    expect(failed).toHaveBeenCalledWith(
      409,
      "Server returned 409. restart_in_progress: agent text",
      "restart_in_progress: agent text",
      "spawn_cancelled",
    );
  });

  it("never joins a typed conflict in the recovery path", async () => {
    vi.mocked(fetch).mockResolvedValue(
      new Response("changed detail", { status: 409, headers: { "AoE-Error-Code": "restart_in_progress" } }),
    );
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: "recovery" }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.error).toBe("An agent restart is already in progress. Wait for it to finish.");
  });
});

describe("useRespawnSession recovery refusals", () => {
  const unknown = "Could not confirm the agent restarted. Check the session before trying again.";

  it.each([
    [409, "sandbox_store_linked", true],
    [409, undefined, false],
    [500, "sandbox_store_linked", false],
  ] as const)("shows linked-store repair only for the typed conflict (%i, %s)", async (status, header, typed) => {
    const message =
      "/home/u/.claude is a symlink, and this Session can change /work/project, the folder it points into. Nothing was deleted. " +
      "Leave /home/u/.claude alone. Use a project or repository folder that does not expose /work/project, then try again.";
    vi.mocked(fetch).mockResolvedValue(
      new Response(JSON.stringify({ error: "sandbox_store_linked", message }), {
        status,
        headers: header ? { "AoE-Error-Code": header } : undefined,
      }),
    );
    const onFailed = vi.fn();
    const { result } = renderHook(() => useRespawnSession("s1", null, { restart: "recovery", onFailed }));
    await act(async () => {
      expect(await result.current.respawn()).toBe(false);
    });
    expect(result.current.error).toBe(typed ? message : unknown);
    expect(onFailed).toHaveBeenCalledWith(status, typed ? message : unknown, message, typed ? header : undefined);
  });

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
