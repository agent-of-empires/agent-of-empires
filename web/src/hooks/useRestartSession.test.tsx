// @vitest-environment jsdom

import { act, cleanup, renderHook } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { makeSession } from "../components/__tests__/fixtures";
import { toastBus } from "../lib/toastBus";
import type { SessionResponse } from "../lib/types";
import {
  currentControlSnapshot,
  flushAsync,
  installAcpFakes,
  lastSocket,
  profileWrapper,
} from "./__tests__/acpHarness";
import { clearAcpCache, useAcpSession } from "./useAcpSession";
import { useRestartSession } from "./useRestartSession";

const info = vi.fn();
const error = vi.fn();

const reply = (status: number, body = "", code?: string) =>
  new Response(body, { status, headers: code ? { "AoE-Error-Code": code } : undefined });

beforeEach(() => {
  toastBus.handler = { info, error, push: vi.fn(), openLink: vi.fn(), action: vi.fn(), infoAction: vi.fn() };
  vi.stubGlobal(
    "fetch",
    vi.fn().mockImplementation(async () => reply(200)),
  );
});

afterEach(() => {
  cleanup();
  toastBus.handler = null;
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});

function setup(over: Partial<SessionResponse>) {
  const session = makeSession({ id: "s1", view: "structured", ...over });
  const { result, rerender } = renderHook((sessions: SessionResponse[]) => useRestartSession(sessions), {
    initialProps: [session],
  });
  const run = (step: (hook: typeof result.current) => void) => act(async () => step(result.current));
  return { session, result, rerender, run };
}

describe("useRestartSession", () => {
  it.each([
    ["structured", "/api/sessions/s1/acp/restart", "{}"],
    ["terminal", "/api/sessions/s1/restart", undefined],
  ] as const)("restarts a %s view Session at once", async (view, path, body) => {
    const { run } = setup({ view });
    await run((hook) => hook.request("s1"));

    expect(fetch).toHaveBeenCalledTimes(1);
    const [url, init] = vi.mocked(fetch).mock.calls[0]!;
    expect([url, init?.method, init?.body]).toEqual([path, "POST", body]);
    expect(String(info.mock.calls[0]?.[0])).toContain("Restarting");
  });

  it.each(["Running", "Waiting"] as const)("asks before restarting a %s agent", async (status) => {
    const { session, result, run } = setup({ status });
    await run((hook) => hook.request("s1"));
    expect(result.current.pending).toEqual(session);
    await run((hook) => hook.cancel());
    expect(result.current.pending).toBeNull();
    expect(fetch).not.toHaveBeenCalled();

    await run((hook) => hook.request("s1"));
    await run((hook) => hook.confirm());
    expect(result.current.pending).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it("asks once the open view shows a turn the session list does not", async () => {
    const calls = installAcpFakes();
    const session = makeSession({ id: "s1", view: "structured", status: "Idle" });
    const { result } = renderHook(
      () => {
        const { state } = useAcpSession("s1");
        const restart = useRestartSession([session]);
        // Runs as the turn is drawn, before the view's own effects save its state.
        useLayoutEffect(() => {
          if (state.turnActive) restart.request("s1");
          // eslint-disable-next-line react-hooks/exhaustive-deps
        }, [state.turnActive]);
        return { state, restart };
      },
      { wrapper: profileWrapper },
    );
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    lastSocket().message(currentControlSnapshot(result.current.state, { ready: true }));
    lastSocket().message({ session_id: "s1", seq: 1, event: { AgentThoughtChunk: { text: "hmm" } } });
    await flushAsync();

    expect(result.current.state.turnActive).toBe(true);
    expect(result.current.restart.pending).toEqual(session);
    await act(async () => result.current.restart.cancel());
    expect(calls.filter(({ url }) => url.endsWith("/acp/restart"))).toEqual([]);
    clearAcpCache("s1");
  });

  it.each([
    ["moved to another view", { view: "terminal" }, ["/api/sessions/s1/restart"]],
    ["gone to sleep", { dormant: true }, []],
  ] as const)("confirms against a Session that has %s since it asked", async (_, change, requests) => {
    const { session, rerender, run } = setup({ status: "Running" });
    await run((hook) => hook.request("s1"));
    rerender([{ ...session, ...change }]);
    await run((hook) => hook.confirm());
    expect(vi.mocked(fetch).mock.calls.map(([url]) => url)).toEqual(requests);
  });

  it("does not ask again once a Session that fell asleep while asking wakes", async () => {
    const { session, result, rerender, run } = setup({ status: "Running" });
    await run((hook) => hook.request("s1"));
    rerender([{ ...session, dormant: true }]);
    rerender([session]);
    expect(result.current.pending).toBeNull();
  });

  const json = (code: string, message?: string) => JSON.stringify({ error: code, message });
  const unconfirmed = "Could not confirm the agent restarted. Check the session before trying again.";

  it.each([
    ["structured", json("session_archived", "Unarchive it first."), "Unarchive it first."],
    [
      "structured",
      "worker_not_stopped: internal details",
      "The previous agent has not finished stopping. Try again shortly.",
    ],
    [
      "structured",
      "We could not confirm which conversation to open.",
      "We could not confirm which conversation to open.",
    ],
    ["structured", "purge_unknown: internal details", unconfirmed],
    ["structured", 'session "s1" was stopped again; resume refused', unconfirmed],
    ["terminal", json("lifecycle_busy", "The session is starting."), "The session is starting."],
    ["terminal", json("restart_failed"), unconfirmed],
  ] as const)("reports a %s view refusal %s in plain words", async (view, body, notice) => {
    vi.mocked(fetch).mockResolvedValue(reply(409, body));
    const { run } = setup({ view });
    await run((hook) => hook.request("s1"));

    expect(fetch).toHaveBeenCalledTimes(1);
    expect(error.mock.calls).toEqual([[notice]]);
  });

  it("takes only the typed conflict for a restart already running", async () => {
    const { run } = setup({});
    vi.mocked(fetch).mockResolvedValueOnce(reply(409, "Other words.", "restart_in_progress"));
    await run((hook) => hook.request("s1"));
    expect(error).not.toHaveBeenCalled();

    vi.mocked(fetch).mockResolvedValueOnce(reply(409, "An agent restart is in progress.", "spawn_cancelled"));
    await run((hook) => hook.request("s1"));
    expect(error.mock.calls).toEqual([["A stop request cancelled the agent restart."]]);
  });

  it("ignores a second press while a restart runs", async () => {
    const response = Promise.withResolvers<Response>();
    vi.mocked(fetch).mockReturnValueOnce(response.promise);
    const { run } = setup({});
    await run((hook) => hook.request("s1"));
    await run((hook) => hook.request("s1"));
    expect(fetch).toHaveBeenCalledTimes(1);

    await act(async () => response.resolve(reply(200)));
    await run((hook) => hook.request("s1"));
    expect(fetch).toHaveBeenCalledTimes(2);
  });
});
