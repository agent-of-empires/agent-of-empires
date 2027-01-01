// @vitest-environment jsdom

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { refreshAgents, useAgentDisplayNames } from "./agentDisplayName";
import { reportError } from "./logger";

vi.mock("./logger", () => ({ reportError: vi.fn() }));

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it("reports a failed agent-name load and retries on reconnect", async () => {
  vi.stubGlobal(
    "fetch",
    vi
      .fn()
      .mockResolvedValueOnce(Response.json([null]))
      .mockResolvedValueOnce(Response.json([{ name: "claude", display_name: "Claude Code" }])),
  );
  const { result } = renderHook(useAgentDisplayNames);

  await waitFor(() => expect(reportError).toHaveBeenCalledWith(expect.any(TypeError)));
  expect(result.current("claude")).toBe("claude");

  act(() => {
    window.dispatchEvent(new Event("online"));
  });
  await waitFor(() => expect(result.current("claude")).toBe("Claude Code"));
});

it("replaces the names a completed load fetched", async () => {
  const claude = (display_name: string) => Response.json([{ name: "claude", display_name }]);
  vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(claude("Claude")).mockResolvedValueOnce(claude("Claude Code")));
  act(() => refreshAgents());
  const { result } = renderHook(useAgentDisplayNames);
  await waitFor(() => expect(result.current("claude")).toBe("Claude"));
  act(() => refreshAgents());
  await waitFor(() => expect(result.current("claude")).toBe("Claude Code"));
});
