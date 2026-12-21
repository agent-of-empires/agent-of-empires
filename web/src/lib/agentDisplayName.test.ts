// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { fetchAgents } from "./api";
import { refreshAgents, resolveAgentProviders, useAgentProviders } from "./agentDisplayName";
import type { AgentInfo } from "./types";

vi.mock("./api", () => ({ fetchAgents: vi.fn() }));

describe("resolveAgentProviders", () => {
  it("gives a legacy claude-code Session the claude row's providers", () => {
    const vertex = [{ id: "vertex", label: "Vertex AI" }];
    const known = new Map([["claude", vertex]]);
    expect(resolveAgentProviders("claude-code", known)).toBe(vertex);
    expect(resolveAgentProviders("codex", known)).toEqual([]);
  });
});

describe("refreshAgents", () => {
  it("replaces the providers a completed load fetched", async () => {
    const claude = (id: string) => [
      { name: "claude", display_name: "Claude", providers: [{ id, label: id }] } as AgentInfo,
    ];
    vi.mocked(fetchAgents).mockResolvedValueOnce(claude("vertex")).mockResolvedValueOnce(claude("cloud"));
    const { result } = renderHook(() => useAgentProviders("claude"));
    await waitFor(() => expect(result.current.map((p) => p.id)).toEqual(["vertex"]));
    act(() => refreshAgents());
    await waitFor(() => expect(result.current.map((p) => p.id)).toEqual(["cloud"]));
  });
});
