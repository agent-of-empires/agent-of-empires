// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import type { RichDiffHunk } from "../../lib/types";

const getSnippetHighlighter = vi.fn();
const useShikiTheme = vi.fn();

vi.mock("../../lib/snippetHighlighter", () => ({
  getSnippetHighlighter: (...args: unknown[]) => getSnippetHighlighter(...args),
  langHintForPath: (path: string) => (path.includes(".") ? (path.split(".").pop() ?? "") : ""),
}));

vi.mock("../useShikiTheme", () => ({
  useShikiTheme: () => useShikiTheme(),
}));

import { useHighlightedLines } from "../useHighlightedLines";

function hunkOf(content: string): RichDiffHunk {
  return {
    old_start: 1,
    old_lines: 1,
    new_start: 1,
    new_lines: 1,
    lines: [{ type: "equal", old_line_num: 1, new_line_num: 1, content }],
  };
}

beforeEach(() => {
  useShikiTheme.mockReturnValue({ theme: "github-dark", appearance: "dark" });
});

afterEach(() => {
  vi.clearAllMocks();
});

describe("useHighlightedLines", () => {
  it("settles tokens with a grid when shiki resolves", async () => {
    const codeToTokens = vi.fn(() => ({
      tokens: [[{ content: "x", color: "#abcdef" }]],
    }));
    getSnippetHighlighter.mockResolvedValue({
      highlighter: { codeToTokens },
      langId: "tsx",
      theme: "github-dark",
    });

    const { result } = renderHook(() => useHighlightedLines([hunkOf("x\n")], "src/example.tsx"));

    await waitFor(() => {
      expect(result.current.tokens).not.toBeNull();
    });
    expect(result.current.tokens).toEqual([[[{ content: "x", color: "#abcdef" }]]]);
    expect(codeToTokens).toHaveBeenCalledWith("x", expect.objectContaining({ lang: "tsx", theme: "github-dark" }));
  });

  it("falls back to empty grid when the highlighter rejects", async () => {
    getSnippetHighlighter.mockRejectedValue(new Error("call to WebAssembly.instantiate() blocked by CSP"));
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    const { result } = renderHook(() => useHighlightedLines([hunkOf("x\n")], "src/example.tsx"));

    await waitFor(() => {
      expect(result.current.tokens).toEqual([]);
    });
    expect(errSpy).toHaveBeenCalled();
    errSpy.mockRestore();
  });
});
