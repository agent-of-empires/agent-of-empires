// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "@testing-library/react";
import type { ReactNode } from "react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark-plus", appearance: "dark" }),
}));

import { ToolDisplayModeProvider, type ToolDensity } from "./ToolDisplayMode";
import { ToolCard } from "./ToolCards";
import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import { fixtures } from "./__fixtures__/toolCalls";

function Wrap({ density, toolKey, children }: { density: ToolDensity; toolKey?: string; children: ReactNode }) {
  return (
    <AgentProfileProvider profile={profileFor(toolKey)}>
      <ToolDisplayModeProvider density={density}>{children}</ToolDisplayModeProvider>
    </AgentProfileProvider>
  );
}

beforeEach(() => {
  window.localStorage.clear();
});

afterEach(() => {
  cleanup();
});

describe("tool-card density", () => {
  it("compact collapses an otherwise-open todo card", () => {
    const { container, rerender } = render(
      <Wrap density="detailed" toolKey="claude">
        <ToolCard tool={fixtures.todoWrite} result={undefined} />
      </Wrap>,
    );
    // <=5 todos default open in detailed mode, so the list body shows.
    expect(container.textContent).toContain("Step one");

    rerender(
      <Wrap density="compact" toolKey="claude">
        <ToolCard tool={fixtures.todoWrite} result={undefined} />
      </Wrap>,
    );
    expect(container.textContent).not.toContain("Step one");
  });
});
