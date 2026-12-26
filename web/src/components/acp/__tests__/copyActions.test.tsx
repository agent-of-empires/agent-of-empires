// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { writeClipboard } from "../../../lib/clipboard";
import { HighlightedBlock } from "../ToolCardChrome";
import { ToolInputBlock, ToolOutputBlock } from "../ToolPayload";

vi.mock("../../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));
vi.mock("../../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "vitesse-dark", appearance: "dark" }),
}));
vi.mock("../../../lib/snippetHighlighter", () => ({
  highlightSnippet: vi.fn().mockResolvedValue(null),
  peekHighlight: () => undefined,
}));

beforeEach(() => {
  vi.mocked(writeClipboard).mockClear();
});

afterEach(cleanup);

const FENCED = "```ts\n  const a = 1;\n```";

describe("copy actions", () => {
  it("a highlighted block copies all of its text, not the truncated view", async () => {
    const full = Array.from({ length: 30 }, (_, i) => `line ${i}`).join("\n");
    const { getByRole, container } = render(<HighlightedBlock text={full} maxLines={5} />);
    expect(container.textContent).not.toContain("line 29");
    fireEvent.click(getByRole("button", { name: "Copy output" }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(full));
  });

  it.each([
    ["a fenced output", "Copy output", <ToolOutputBlock text={FENCED} />],
    ["a fenced input field", "Copy snippet", <ToolInputBlock rawText={JSON.stringify({ snippet: FENCED })} />],
    // claude-agent-acp wraps shell output in a console fence, which is not part of the output.
    ["fenced shell output", "Copy output", <HighlightedBlock text={`\`\`\`console\n${FENCED}\n\`\`\``} />],
  ])("copying %s keeps its own fences", async (_, name, block) => {
    const { getByRole } = render(block);
    fireEvent.click(getByRole("button", { name }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(FENCED));
  });
});
