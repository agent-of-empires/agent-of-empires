import { describe, expect, it } from "vitest";
import {
  cursorLineIndex,
  pointerPaneCell,
  buttonMouseBytes,
  unwrapPointer,
  wheelMouseBytes,
  wheelNotches,
} from "../liveMouse";

const bytes = (...n: number[]) => new Uint8Array(n);
const ascii = (s: string) => new Uint8Array([...s].map((c) => c.charCodeAt(0)));

describe("wheelMouseBytes", () => {
  it("encodes SGR wheel up/down at a 1-based cell", () => {
    expect(wheelMouseBytes(true, true, 3, 3)).toEqual(ascii("\x1b[<64;3;3M"));
    expect(wheelMouseBytes(false, true, 3, 3)).toEqual(ascii("\x1b[<65;3;3M"));
  });

  it("encodes legacy X10 wheel up/down (value + 32, ESC [ M prefix)", () => {
    expect(wheelMouseBytes(true, false, 3, 3)).toEqual(bytes(0x1b, 0x5b, 0x4d, 64 + 32, 3 + 32, 3 + 32));
    expect(wheelMouseBytes(false, false, 3, 3)).toEqual(bytes(0x1b, 0x5b, 0x4d, 65 + 32, 3 + 32, 3 + 32));
  });
});

describe("buttonMouseBytes", () => {
  it("encodes SGR press/release for left/middle/right (M vs m)", () => {
    expect(buttonMouseBytes(0, false, false, true, 5, 7)).toEqual(ascii("\x1b[<0;5;7M"));
    expect(buttonMouseBytes(1, false, false, true, 5, 7)).toEqual(ascii("\x1b[<1;5;7M"));
    expect(buttonMouseBytes(2, false, false, true, 5, 7)).toEqual(ascii("\x1b[<2;5;7M"));
    expect(buttonMouseBytes(0, true, false, true, 5, 7)).toEqual(ascii("\x1b[<0;5;7m"));
  });

  it("encodes legacy X10 press with the motion bit and value + 32", () => {
    expect(buttonMouseBytes(0, false, false, false, 3, 3)).toEqual(bytes(0x1b, 0x5b, 0x4d, 0 + 32, 3 + 32, 3 + 32));
    expect(buttonMouseBytes(0, false, true, false, 3, 3)).toEqual(bytes(0x1b, 0x5b, 0x4d, 32 + 32, 3 + 32, 3 + 32));
  });
});

describe("wheelNotches", () => {
  it("converts accumulated pixels into whole notches and keeps the remainder", () => {
    expect(wheelNotches(50, 16, 8)).toEqual({ notches: 3, remainder: 2 });
    expect(wheelNotches(-50, 16, 8)).toEqual({ notches: -3, remainder: -2 });
  });
});

describe("cursorLineIndex", () => {
  it("keeps the mapping when scrolled back (screenRows < lines.length)", () => {
    expect(cursorLineIndex(120, 72, 0)).toBe(48);
    expect(cursorLineIndex(120, 72, 63)).toBe(111);
  });
});

describe("pointerPaneCell", () => {
  it("subtracts a non-zero pane origin", () => {
    expect(pointerPaneCell(10, 5, { cols: 164, rows: 71, left: 0, top: 1 })).toEqual({
      col: 10,
      row: 5,
    });
    expect(pointerPaneCell(340, 5, { cols: 164, rows: 71, left: 165, top: 1 })).toEqual({
      col: 164,
      row: 5,
    });
    expect(pointerPaneCell(170, 5, { cols: 164, rows: 71, left: 165, top: 1 })).toEqual({
      col: 5,
      row: 5,
    });
  });
});

describe("unwrapPointer", () => {
  // Line 0 is one row, line 1 wraps into three (the middle row one cell short for a deferred wide glyph), line 2 is one row.
  const source = [
    { line: 0, wrap: 0 },
    { line: 1, wrap: 0 },
    { line: 1, wrap: 1 },
    { line: 1, wrap: 2 },
    { line: 2, wrap: 0 },
  ];
  const widths = [5, 40, 39, 10, 3];
  const rowWidth = (i: number) => widths[i]!;

  it.each([
    ["an unwrapped row", 0, 7, 0, { compositeRow: 0, compositeCol: 7 }],
    ["a wrapped line's first row", 1, 7, 0, { compositeRow: 1, compositeCol: 7 }],
    ["a continuation row", 2, 7, 0, { compositeRow: 1, compositeCol: 47 }],
    ["a later continuation after a short row", 3, 7, 0, { compositeRow: 1, compositeCol: 86 }],
    ["the line after a wrap", 4, 2, 0, { compositeRow: 2, compositeCol: 2 }],
    ["a screen starting below history", 4, 2, 1, { compositeRow: 1, compositeCol: 2 }],
    ["a row above the content", -2, 3, 0, { compositeRow: -2, compositeCol: 3 }],
    ["a row below the content", 6, 3, 0, { compositeRow: 4, compositeCol: 3 }],
  ])("maps %s", (_n, row, col, screenTop, want) => {
    expect(unwrapPointer(row, col, source, rowWidth, screenTop)).toEqual(want);
  });
});
