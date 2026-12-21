// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { fetchAgents } from "./api";
import { refreshAgents, useAgentDisplayNames } from "./agentDisplayName";
import type { AgentInfo } from "./types";

vi.mock("./api", () => ({ fetchAgents: vi.fn() }));

describe("refreshAgents", () => {
  it("replaces the names a completed load fetched", async () => {
    const claude = (display_name: string) => [{ name: "claude", display_name } as AgentInfo];
    vi.mocked(fetchAgents).mockResolvedValueOnce(claude("Claude")).mockResolvedValueOnce(claude("Claude Code"));
    const { result } = renderHook(() => useAgentDisplayNames());
    await waitFor(() => expect(result.current("claude")).toBe("Claude"));
    act(() => refreshAgents());
    await waitFor(() => expect(result.current("claude")).toBe("Claude Code"));
  });
});
