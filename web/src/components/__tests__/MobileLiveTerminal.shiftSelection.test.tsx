// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, fireEvent } from "@testing-library/react";
import { installResizeObserver, linesFrame, renderLiveTerminal } from "./liveTerminalHarness";
import { selectedTerminalText } from "../live-terminal/useShiftSelection";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));
installResizeObserver();

const SCREEN_ROWS = 2;
const rowEls = () =>
  [...document.querySelectorAll("[data-live-content] > div")].filter((el) => !el.hasAttribute("aria-hidden"));

// jsdom has no layout. The screen is the bottom SCREEN_ROWS rendered rows, as a terminal stuck to the bottom shows
// them: clientY picks one and clientX is the column in it, across the row's spans. Its selection text joins rows
// without the newline a browser adds.
beforeEach(() => {
  document.caretPositionFromPoint = (x: number, y: number) => {
    const row = rowEls().slice(-SCREEN_ROWS)[y];
    if (!row) return null;
    const walker = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
    let left = x;
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      const len = n.textContent!.length;
      if (left <= len) return { offsetNode: n, offset: left } as unknown as CaretPosition;
      left -= len;
    }
    return null;
  };
});
afterEach(() => {
  delete (document as { caretPositionFromPoint?: unknown }).caretPositionFromPoint;
  document.getSelection()?.removeAllRanges();
});

const pointer = { pointerType: "mouse", pointerId: 1, button: 0, shiftKey: true };
const at = (clientX: number, clientY: number) => ({ ...pointer, clientX, clientY });
const frame = (lines: string[], cursorRow: number | null = null) =>
  linesFrame(lines, {
    rows: SCREEN_ROWS,
    cursor: cursorRow === null ? null : { x: 3, y: cursorRow - Math.max(0, lines.length - SCREEN_ROWS) },
  });

const rowTexts = () => rowEls().map((el) => el.textContent?.trimEnd());

it.each([
  // What output does between the press and the first move; the frames before and after; the press [row, column] on
  // screen; whether the cursor sits on the last line; what the drag to the end of the bottom row selects.
  ["repaints the pressed row", ["alpha one", "beta"], ["alpha two", "beta"], [0, 6], false, "onebeta"],
  [
    "scrolls the pressed row up a line",
    ["alpha one", "beta"],
    ["alpha one", "beta", "gamma"],
    [0, 6],
    false,
    "onebeta",
  ],
  // The pressed row holds the cursor, then loses it to the new line, so it renders as a different subtree.
  [
    "moves the cursor off the pressed row and scrolls it",
    ["alpha", "beta row"],
    ["alpha", "beta row", "gamma"],
    [1, 2],
    true,
    "ta row",
  ],
] as const)(
  "a Shift-drag copies from the pressed text when output %s",
  (_, before, after, [row, col], cursor, selected) => {
    const show = (lines: readonly string[]) => frame([...lines], cursor ? lines.length - 1 : null);
    const view = renderLiveTerminal({ frame: show(before) });
    fireEvent.pointerDown(view.scroller, at(col, row));
    view.rerenderWith({ frame: show(after) });
    fireEvent.pointerMove(view.scroller, at(before.at(-1)!.length, 1));
    expect(selectedTerminalText(document.getSelection())).toBe(selected);
    expect(rowTexts(), "output pauses from the press").toEqual([...before]);
  },
);

it.each([
  [
    "a cancelled pointer",
    (view: ReturnType<typeof renderLiveTerminal>) => fireEvent.pointerCancel(view.scroller, pointer),
  ],
  ["a release outside the terminal", () => fireEvent.mouseUp(document)],
  ["the window losing focus", () => act(() => void window.dispatchEvent(new Event("blur")))],
] as const)("output resumes after %s ends a Shift press", (_, endPress) => {
  const view = renderLiveTerminal({ frame: frame(["alpha", "beta"]) });
  fireEvent.pointerDown(view.scroller, at(2, 0));
  view.rerenderWith({ frame: frame(["alpha", "beta", "gamma"]) });
  expect(rowTexts(), "held while pressed").toEqual(["alpha", "beta"]);
  endPress(view);
  expect(rowTexts()).toEqual(["alpha", "beta", "gamma"]);
});
