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
// The rows on screen, top first, by the text each starts with; a test shifts them to scroll.
let screenRows: string[] = [];

// jsdom has no layout: clientY picks the screen row and clientX is the column in it. Its selection text joins rows
// without the newline a browser adds.
beforeEach(() => {
  screenRows = [...ROWS];
  document.caretPositionFromPoint = (x: number, y: number) => {
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      if (n.textContent!.startsWith(screenRows[y]!)) return { offsetNode: n, offset: x } as unknown as CaretPosition;
    }
    return null;
  };
});
afterEach(() => {
  delete (document as { caretPositionFromPoint?: unknown }).caretPositionFromPoint;
  document.getSelection()?.removeAllRanges();
});

it.each(["repaints", "repaints after a move to the press point", "shifts up a line"] as const)(
  "starts a Shift-drag at the pressed text when the pressed row %s before the drag moves on",
  (change) => {
    const frame = (n: number, extra: string[] = []) =>
      linesFrame([`${ROWS[0]} ${n}`, ROWS[1], ...extra], { rows: 2 + extra.length, history: 0 });
    const view = renderLiveTerminal({ frame: frame(1) });
    const pointer = { pointerType: "mouse", pointerId: 1, button: 0, shiftKey: true };
    const at = (clientX: number, clientY: number) => ({ ...pointer, clientX, clientY });
    fireEvent.pointerDown(view.scroller, at("COPYME ".length, 0));
    if (change === "shifts up a line") {
      // Output adds a line and the pressed row, kept as it was, scrolls up: the press point now holds the next row.
      view.rerenderWith({ frame: frame(1, ["third row"]) });
      screenRows = [ROWS[1], "third row"];
      fireEvent.pointerMove(view.scroller, at("third".length, 1));
      expect(selectedTerminalText(document.getSelection())).toBe("alpha beta gamma 1second rowthird");
      return;
    }
    if (change === "repaints after a move to the press point")
      fireEvent.pointerMove(view.scroller, at("COPYME ".length, 0));
    view.rerenderWith({ frame: frame(2) });
    fireEvent.pointerMove(view.scroller, at("second".length, 1));
    expect(selectedTerminalText(document.getSelection())).toBe("alpha beta gamma 2second");
  },
);
