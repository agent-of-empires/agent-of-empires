// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { fireEvent } from "@testing-library/react";
import { installResizeObserver, linesFrame, renderLiveTerminal } from "./liveTerminalHarness";
import { selectedTerminalText } from "../live-terminal/useShiftSelection";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));
installResizeObserver();

const ROWS = ["COPYME alpha beta gamma", "second row"];

// jsdom has no layout: clientY picks the row by its text and clientX is the column in it. Its selection text joins
// rows without the newline a browser adds.
beforeEach(() => {
  document.caretPositionFromPoint = (x: number, y: number) => {
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      if (n.textContent!.startsWith(ROWS[y])) return { offsetNode: n, offset: x } as unknown as CaretPosition;
    }
    return null;
  };
});
afterEach(() => {
  delete (document as { caretPositionFromPoint?: unknown }).caretPositionFromPoint;
  document.getSelection()?.removeAllRanges();
});

it("starts a Shift-drag at the press when the pressed row repaints before the first move", () => {
  const frame = (n: number) => linesFrame([`${ROWS[0]} ${n}`, ROWS[1]], { rows: 2, history: 0 });
  const view = renderLiveTerminal({ frame: frame(1) });
  const pointer = { pointerType: "mouse", pointerId: 1, button: 0, shiftKey: true };
  fireEvent.pointerDown(view.scroller, { ...pointer, clientX: "COPYME ".length, clientY: 0 });
  view.rerenderWith({ frame: frame(2) });
  fireEvent.pointerMove(view.scroller, { ...pointer, clientX: "second".length, clientY: 1 });
  expect(selectedTerminalText(document.getSelection())).toBe("alpha beta gamma 2second");
});
