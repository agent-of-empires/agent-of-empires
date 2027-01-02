// @vitest-environment jsdom

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { useAgentDisplayNames } from "./agentDisplayName";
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
