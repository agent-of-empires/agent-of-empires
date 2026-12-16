// @vitest-environment jsdom
//
// Each block of the structured view offers a copy of its own content. The clipboard is
// mocked: what matters here is the text each button hands over.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { writeClipboard } from "../../../lib/clipboard";
import { ElicitationAnswerCard } from "../ElicitationAnswerCard";
import { HighlightedBlock, RawBlock } from "../ToolCardChrome";

vi.mock("../../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));
vi.mock("../../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "vitesse-dark", appearance: "dark" }),
}));
vi.mock("../../../lib/snippetHighlighter", () => ({
  highlightSnippet: vi.fn().mockResolvedValue(null),
  peekHighlight: () => undefined,
}));
vi.mock("../../../hooks/useHighlightedLines", () => ({ useHighlightedLines: () => ({ tokens: null }) }));

beforeEach(() => {
  vi.mocked(writeClipboard).mockClear();
});

afterEach(cleanup);

describe("copy actions", () => {
  it("tool input and output copy exactly the text shown", () => {
    const { getByRole } = render(
      <>
        <RawBlock label="input" text='{"path":"a.rs"}' />
        <RawBlock label="output" text="fn a() {}" />
      </>,
    );
    fireEvent.click(getByRole("button", { name: "Copy input" }));
    expect(writeClipboard).toHaveBeenLastCalledWith('{"path":"a.rs"}');
    fireEvent.click(getByRole("button", { name: "Copy output" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("fn a() {}");
  });

  it("a highlighted block copies all of its text, not the truncated view", async () => {
    const full = Array.from({ length: 30 }, (_, i) => `line ${i}`).join("\n");
    const { getByRole, container } = render(<HighlightedBlock text={full} maxLines={5} />);
    expect(container.textContent).not.toContain("line 29");
    fireEvent.click(getByRole("button", { name: "Copy output" }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(full));
  });

  it("answers copy as bold questions followed by the answer", () => {
    const { getByRole } = render(
      <ElicitationAnswerCard
        answers={[
          { question: "Which env?", answer: "staging" },
          { question: "Dry run?", answer: "yes" },
        ]}
      />,
    );
    fireEvent.click(getByRole("button", { name: "Copy answers" }));
    expect(writeClipboard).toHaveBeenCalledWith("**Which env?**\nstaging\n\n**Dry run?**\nyes");
  });
});
