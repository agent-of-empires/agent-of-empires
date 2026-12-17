import { describe, it, expect } from "vitest";
import { findMatches } from "./findMatches";

describe("findMatches", () => {
  it("supports regex search without looping on zero-width matches", () => {
    const d = findMatches([{ side: "old", lineNumber: 1, text: "foo123bar" }], "\\d+", { regex: true });
    expect(d.map((x) => [x.startCol, x.endCol])).toEqual([[3, 6]]);

    const m = findMatches([{ side: "old", lineNumber: 1, text: "abc" }], "x*", {
      regex: true,
    });
    expect(m.length).toBeGreaterThan(0);
    expect(m.every((x) => x.startCol === x.endCol)).toBe(true);
  });
});
