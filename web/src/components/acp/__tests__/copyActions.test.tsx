// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { writeClipboard } from "../../../lib/clipboard";
import { HighlightedBlock } from "../ToolCardChrome";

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

describe("copy actions", () => {
  it("a highlighted block copies all of its text, not the truncated view", async () => {
    const full = Array.from({ length: 30 }, (_, i) => `line ${i}`).join("\n");
    const { getByRole, container } = render(<HighlightedBlock text={full} maxLines={5} />);
    expect(container.textContent).not.toContain("line 29");
    fireEvent.click(getByRole("button", { name: "Copy output" }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(full));
  });
});
