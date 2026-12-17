// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "@testing-library/react";

import { DiffCommentsUserCard } from "../../comments/DiffCommentsUserCard";
import type { DiffCommentsCardPayload } from "../../comments/buildPrompt";
import type { DiffComment } from "../../comments/types";

vi.mock("../../../../lib/snippetHighlighter", () => ({
  highlightSnippet: () => Promise.resolve(null),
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

afterEach(cleanup);

describe("DiffCommentsUserCard", () => {
  it("renders body, path, side and plain snippet, without framing when blank", () => {
    const c = renderCard({ comments: [comment({ body: "fix this", filePath: "src/widget.ts", side: "old" })] });
    for (const t of ["fix this", "src/widget.ts", "old", "line 10"]) expect(c.textContent).toContain(t);
    expect(c.querySelector("pre")?.textContent).toBe("const x = 1;");
    expect(c.querySelectorAll(".border-l-2")).toHaveLength(0);
  });
});
