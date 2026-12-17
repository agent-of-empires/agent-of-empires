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
