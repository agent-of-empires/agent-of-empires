// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

import { writeClipboard } from "../../../../lib/clipboard";
import { DiffCommentsUserCard } from "../../comments/DiffCommentsUserCard";
import type { DiffCommentsCardPayload } from "../../comments/buildPrompt";
import type { DiffComment } from "../../comments/types";

vi.mock("../../../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

const highlighter = vi.hoisted(() => ({ loaded: false }));
vi.mock("../../../../lib/snippetHighlighter", () => ({
  highlightSnippet: (code: string) =>
    Promise.resolve(highlighter.loaded ? `<pre class="shiki"><code>${code}</code></pre>` : null),
  DEFAULT_SHIKI_THEME: "github-dark",
}));

const comment = (over: Partial<DiffComment> = {}): DiffComment => ({
  id: "c1",
  filePath: "src/app.ts",
  side: "new",
  startLine: 10,
  endLine: 10,
  body: "looks good",
  capturedSnippet: "const x = 1;",
  createdAt: "2026-01-01T00:00:00Z",
  ...over,
});

const renderCard = (over: Partial<DiffCommentsCardPayload> = {}) =>
  render(
    <DiffCommentsUserCard payload={{ intro: "", outro: "", isMultiRepo: false, comments: [comment()], ...over }} />,
  ).container;

afterEach(() => {
  cleanup();
  highlighter.loaded = false;
});

describe("DiffCommentsUserCard", () => {
  it("renders body, path, side and plain snippet, without framing when blank", () => {
    const c = renderCard({ comments: [comment({ body: "fix this", filePath: "src/widget.ts", side: "old" })] });
    for (const t of ["fix this", "src/widget.ts", "old", "line 10"]) expect(c.textContent).toContain(t);
    expect(c.querySelector("pre")?.textContent).toBe("const x = 1;");
    expect(c.querySelectorAll(".border-l-2")).toHaveLength(0);
  });

  it("clears highlighted output when the same slot is reused with an unresolved language (#3974)", async () => {
    highlighter.loaded = true;
    const card = (over: Partial<DiffComment>) => (
      <DiffCommentsUserCard
        payload={{ intro: "", outro: "", isMultiRepo: false, comments: [comment({ id: "c1", ...over })] }}
      />
    );
    const { container, rerender } = render(card({ capturedSnippet: "const y = 2;", language: "typescript" }));
    await waitFor(() => expect(container.querySelector("pre.shiki")).toBeTruthy());

    highlighter.loaded = false;
    rerender(card({ capturedSnippet: "plain text body", language: undefined, filePath: "NOTES" }));

    expect(container.querySelector("pre.shiki")).toBeNull();
    expect(container.querySelector("pre")?.textContent).toBe("plain text body");
  });
});

describe("DiffCommentsUserCard copy", () => {
  it("copies the prompt the agent received, with its framing and comments", () => {
    const { getByRole } = render(
      <DiffCommentsUserCard
        payload={{
          intro: "Please review.",
          outro: "Thanks.",
          isMultiRepo: false,
          comments: [comment({ body: "rename this" })],
        }}
      />,
    );
    fireEvent.click(getByRole("button", { name: "Copy prompt" }));
    const copied = vi.mocked(writeClipboard).mock.lastCall?.[0] ?? "";
    expect(copied.startsWith("Please review.")).toBe(true);
    expect(copied).toContain("### `src/app.ts` line 10 (new)");
    expect(copied).toContain("rename this");
    expect(copied.trimEnd().endsWith("Thanks.")).toBe(true);
  });
});
