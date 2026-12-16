// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";

import { loadDiffScope, saveDiffScope } from "../diffScope";

afterEach(() => localStorage.clear());

describe("diff scope", () => {
  it("remembers a picked scope per Session, Branch by default", () => {
    saveDiffScope("a", "uncommitted");
    saveDiffScope("b", "uncommitted");
    expect([loadDiffScope("a"), loadDiffScope("b"), loadDiffScope("c"), loadDiffScope(null)]).toEqual([
      "uncommitted",
      "uncommitted",
      "branch",
      "branch",
    ]);
    saveDiffScope("a", "branch");
    expect(JSON.parse(localStorage.getItem("aoe-diff-scope")!)).toEqual({ b: "uncommitted" });
  });
});
