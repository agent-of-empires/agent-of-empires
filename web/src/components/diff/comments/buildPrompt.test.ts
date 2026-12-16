import { describe, it, expect } from "vitest";
import { buildCommentsMarkdown, parseDiffCommentsSentinel } from "./buildPrompt";
import type { DiffComment } from "./types";

/** The legacy base64 sentinel encoder that older persisted prompts carry. */
function legacySentinel(payload: object): string {
  const bin = String.fromCharCode(...new TextEncoder().encode(JSON.stringify(payload)));
  return `<!-- aoe:diff-comments:v1 ${btoa(bin)} -->\nbody\n`;
}

function mk(partial: Partial<DiffComment>): DiffComment {
  return {
    id: "c1",
    filePath: "src/foo.rs",
    side: "new",
    startLine: 10,
    endLine: 10,
    body: "body",
    capturedSnippet: "let x = 1;",
    language: "rust",
    createdAt: "2025-01-01T00:00:00Z",
    ...partial,
  };
}

const md = (c: Partial<DiffComment>, isMultiRepo = false) => buildCommentsMarkdown([mk(c)], { isMultiRepo });

describe("buildCommentsMarkdown", () => {
  it.each<[Partial<DiffComment>, boolean, string]>([
    [{ endLine: 14 }, false, "### `src/foo.rs` lines 10-14 (new)"],
    [{}, false, "```rust\nlet x = 1;\n```"],
    [{ repoName: "repoA" }, true, "### [repoA] `src/foo.rs`"],
  ])("renders %j (multi=%s) with %j", (c, multi, expected) => {
    expect(md(c, multi)).toContain(expected);
  });

  it("expands the fence past backticks inside the snippet", () => {
    const out = md({ capturedSnippet: "before\n```\ninner\n```\nafter", language: "" });
    expect(out).toMatch(/^### .*\n\n````\n/m);
    expect(out).toContain("```\ninner\n```");
  });
});

describe("parseDiffCommentsSentinel", () => {
  it("round-trips a legacy payload, including snippets containing -->", () => {
    const comment = mk({ body: "needs error handling", capturedSnippet: "<!-- x -->\nlet x = 1;" });
    const payload = parseDiffCommentsSentinel(
      legacySentinel({ intro: "Take a look:", outro: "Thanks.", isMultiRepo: false, comments: [comment] }),
    );
    expect(payload).toEqual({ intro: "Take a look:", outro: "Thanks.", isMultiRepo: false, comments: [comment] });
  });
});
