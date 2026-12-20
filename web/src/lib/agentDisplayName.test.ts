import { describe, expect, it } from "vitest";
import { resolveAgentProviders } from "./agentDisplayName";

describe("resolveAgentProviders", () => {
  it("gives a legacy claude-code Session the claude row's providers", () => {
    const vertex = [{ id: "vertex", label: "Vertex AI" }];
    const known = new Map([["claude", vertex]]);
    expect(resolveAgentProviders("claude-code", known)).toBe(vertex);
    expect(resolveAgentProviders("codex", known)).toEqual([]);
  });
});
