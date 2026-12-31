// @vitest-environment jsdom
//
// A run folds into a group by re-parenting its cards. The store keeps a card the
// reader opened open across that.

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark-plus", appearance: "dark" }),
}));

import { AgentProfileProvider } from "../../lib/agentProfileContext";
import type { ToolCardProps } from "./ToolCardChrome";
import { ToolGroupCard } from "./GroupToolCards";
import { ToolCard } from "./ToolCards";
import { ToolDisplayModeProvider, type ToolDensity } from "./ToolDisplayMode";
import { ToolExpansionProvider } from "./ToolExpansion";
import { makeCompletion, makeToolCall } from "./__fixtures__/toolCalls";

afterEach(cleanup);

const items: (ToolCardProps & { kind: string })[] = ["a", "b", "c"].map((id) => ({
  tool: makeToolCall({
    id,
    name: "Read",
    kind: "read",
    args_preview: JSON.stringify({ file_path: `/tmp/${id}.rs` }),
  }),
  result: makeCompletion({ toolCallId: id, text: `contents-of-${id}` }),
  kind: "read",
}));

function Thread({ folded, density }: { folded: boolean; density: ToolDensity }) {
  return (
    <AgentProfileProvider profile={null}>
      <ToolDisplayModeProvider density={density}>
        <ToolExpansionProvider>
          {folded ? (
            <ToolGroupCard items={items} />
          ) : (
            items.map((i) => <ToolCard key={i.tool.id} tool={i.tool} result={i.result} />)
          )}
        </ToolExpansionProvider>
      </ToolDisplayModeProvider>
    </AgentProfileProvider>
  );
}

const header = (name: RegExp) => screen.getAllByRole("button", { name })[0]!;

describe("folding a run into a group", () => {
  it.each<ToolDensity>(["detailed", "compact"])("keeps a card the reader opened visible (%s)", (density) => {
    const { container, rerender } = render(<Thread folded={false} density={density} />);
    expect(container.textContent).not.toContain("contents-of-b");
    fireEvent.click(header(/b\.rs/));
    expect(container.textContent).toContain("contents-of-b");

    rerender(<Thread folded density={density} />);
    expect(container.textContent).toContain("3 actions");
    expect(container.textContent).toContain("contents-of-b");
    expect(container.textContent).not.toContain("contents-of-a");
  });
});
