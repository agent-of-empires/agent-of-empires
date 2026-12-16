// @vitest-environment jsdom
//
// Transcript tool-card density (#1767). Pins the pieces that give the
// user back a scannable view after plan approval without touching the
// automatic grouping in AcpRuntime:
//   - useToolDensityPref persists to localStorage and defaults detailed,
//   - compact mode collapses an otherwise-open card (a <=5 item todo),
//   - errored cards stay auto-open even in compact mode so a failure is
//     never hidden (#1467).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark-plus", appearance: "dark" }),
}));

import { ToolDisplayModeProvider, useToolDensityPref, type ToolDensity } from "./ToolDisplayMode";
import { ToolCard } from "./ToolCards";
import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import { fixtures, makeError } from "./__fixtures__/toolCalls";

const STORAGE_KEY = "aoe.acp.toolDensity.v1";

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

describe("useToolDensityPref", () => {
  it("defaults detailed, toggles with persistence, and initialises from storage", () => {
    const { result, unmount } = renderHook(() => useToolDensityPref());
    expect(result.current[0]).toBe("detailed");
    act(() => result.current[1]());
    expect(result.current[0]).toBe("compact");
    expect(window.localStorage.getItem(STORAGE_KEY)).toBe("compact");
    unmount();
    const reloaded = renderHook(() => useToolDensityPref());
    expect(reloaded.result.current[0]).toBe("compact");
    act(() => reloaded.result.current[1]());
    expect(reloaded.result.current[0]).toBe("detailed");
    expect(window.localStorage.getItem(STORAGE_KEY)).toBe("detailed");
  });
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

  it("keeps an errored card open even in compact mode", () => {
    const { container } = render(
      <Wrap density="compact">
        <ToolCard tool={fixtures.bash} result={makeError({ toolCallId: "bash-1", text: "boom" })} />
      </Wrap>,
    );
    expect(container.textContent).toContain("boom");
  });
});
