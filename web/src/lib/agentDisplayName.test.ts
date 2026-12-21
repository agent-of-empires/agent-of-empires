// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { fetchAgents } from "./api";
import {
  refreshAgents,
  resolveAgentProviders,
  setAgentNames,
  useAgentDisplayNames,
  useAgentProviders,
} from "./agentDisplayName";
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

  it("keeps the global providers when a project-scoped list renames the agents", async () => {
    const wrapper = {
      name: "wrapper",
      display_name: "Wrapper",
      providers: [{ id: "vertex", label: "Vertex" }],
    } as AgentInfo;
    vi.mocked(fetchAgents).mockResolvedValue([wrapper]);
    const { result } = renderHook(() => ({ providers: useAgentProviders("wrapper"), name: useAgentDisplayNames() }));
    act(() => refreshAgents());
    await waitFor(() => expect(result.current.providers.map((p) => p.id)).toEqual(["vertex"]));
    act(() => setAgentNames([{ ...wrapper, display_name: "Renamed", providers: [] }]));
    expect(result.current.name("wrapper")).toBe("Renamed");
    expect(result.current.providers.map((p) => p.id)).toEqual(["vertex"]);
  });
});
