import { describe, expect, it } from "vitest";
import { applyShellCompletion, shellCompletions } from "../shellCompletion";

const FILES = ["src/main.rs", "src/lib.rs", "src/tui/app.rs", "README.md", "my file.txt", "a;b", "-rf", "src/$x"];

describe("shellCompletions", () => {
  it.each([
    ["git stat", ["status"]],
    ["git s", ["show", "stash", "status", "switch"]],
    ["gi", ["git"]],
    ["cat sr", ["src/"]],
    ["cat src/", ["src/lib.rs", "src/main.rs", "src/tui/"]],
    ["ls; cat RE", ["README.md"]],
    ["git add src/t", ["src/tui/"]],
    // Unsafe names never appear, and an unsafe word gets nothing.
    ["cat my", []],
    ["cat a", []],
    ["rm -", []],
    ["cat $(", []],
    ["", []],
    ["git status", []],
  ])("%j suggests %j", (draft, expected) => {
    expect(shellCompletions(draft, draft.length, FILES)?.candidates.map((c) => c.insert) ?? []).toEqual(expected);
  });

  it("completes only the word before the caret and keeps the suffix", () => {
    const value = "git stat --short";
    const caret = "git stat".length;
    const found = shellCompletions(value, caret, FILES)!;
    expect(applyShellCompletion(value, caret, found.start, found.candidates[0]!)).toEqual({
      value: "git status --short",
      caret: "git status".length,
    });
    const dir = shellCompletions("cat sr", 6, FILES)!;
    expect(applyShellCompletion("cat sr", 6, dir.start, dir.candidates[0]!)).toEqual({ value: "cat src/", caret: 8 });
    const end = shellCompletions("gi", 2, FILES)!;
    expect(applyShellCompletion("gi", 2, end.start, end.candidates[0]!)).toEqual({ value: "git ", caret: 4 });
  });
});
