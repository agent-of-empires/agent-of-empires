import { describe, it, expect } from "vitest";
import { targetScrollFraction } from "../scrollFraction";

type Meta = Parameters<typeof targetScrollFraction>[0];

// Minimal FileDiffMetadata shape that `changedLines` walks: one hunk with a
// single "change" segment. `additionLineIndex` is 0-based; changedLines emits
// 1-based new-side line numbers (index + 1).
function metaWithNewLines(firstNewLine: number, count: number): Meta {
  const additionLines = Array.from({ length: firstNewLine - 1 + count }, (_, i) => `line ${i + 1}\n`);
  return {
    hunks: [
      {
        hunkContent: [
          { type: "change", deletions: 0, additions: count, deletionLineIndex: 0, additionLineIndex: firstNewLine - 1 },
        ],
      },
    ],
    deletionLines: [],
    additionLines,
  } as unknown as Meta;
}

describe("targetScrollFraction", () => {
  it("ranks changed new lines, snaps unchanged targets to the nearest, and returns 0 for a single row", () => {
    const meta = metaWithNewLines(10, 3); // changed new lines 10, 11, 12
    expect(targetScrollFraction(meta, 10, 100)).toBe(0);
    expect(targetScrollFraction(meta, 11, 100)).toBe(0.5);
    expect(targetScrollFraction(meta, 12, 100)).toBe(1);
    expect(targetScrollFraction(meta, 500, 100)).toBe(1); // beyond last changed -> last row
    expect(targetScrollFraction(meta, 1, 100)).toBe(0); // before first changed -> first row
    const single = metaWithNewLines(42, 1);
    expect(targetScrollFraction(single, 42, 100)).toBe(0);
    expect(targetScrollFraction(single, 9, 100)).toBe(0);
  });
});
