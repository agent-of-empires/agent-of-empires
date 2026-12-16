// @vitest-environment jsdom
// Row nodes must survive streamed frames, or a selection in progress collapses, and trimming
// blank rows must not cut off output that arrived meanwhile.

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, screen } from "@testing-library/react";
import { installResizeObserver, linesFrame, renderLiveTerminal, stubElementSize } from "./liveTerminalHarness";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));

const SHRINK_DELAY_MS = 1500;
stubElementSize({ clientWidth: () => 240, clientHeight: () => 600 });
const observers = installResizeObserver();

beforeEach(() => {
  vi.useFakeTimers();
  observers.clear();
});
afterEach(() => vi.useRealTimers());

const rowOf = (text: string) => screen.getByText(text).parentElement;

it("keeps unchanged row nodes when the agent appends lines", () => {
  const view = renderLiveTerminal({ frame: linesFrame(["alpha", "beta", "$ "], { rows: 3, history: 0 }) });
  const [alpha, beta] = [rowOf("alpha"), rowOf("beta")];
  view.rerenderWith({ frame: linesFrame(["alpha", "beta", "gamma", "delta", "$ "], { rows: 3, history: 2 }) });
  expect(rowOf("alpha")).toBe(alpha);
  expect(rowOf("beta")).toBe(beta);
  expect(screen.getByText("delta")).toBeTruthy();
});

it("trims to the rows present when the shrink fires, not those when it was scheduled", () => {
  const blank = (n: number) => Array.from({ length: n }, () => "");
  const rows = 30;
  const full = linesFrame(
    Array.from({ length: rows }, (_, i) => `seq ${i + 1}`),
    { rows, history: 0 },
  );
  const cleared = linesFrame(["$ ", ...blank(rows - 1)], { rows, history: 0 });
  const listing = Array.from({ length: 12 }, (_, i) => `file ${i + 1}`);
  const listed = linesFrame(["$ ls -la", ...listing, "$ ", ...blank(rows - 14)], { rows, history: 0 });
  const view = renderLiveTerminal({ frame: full });
  expect(view.rowCount()).toBe(rows);

  view.rerenderWith({ frame: cleared });
  act(() => vi.advanceTimersByTime(SHRINK_DELAY_MS / 2));
  // The listing lands while the shrink scheduled by `clear` is still pending.
  view.rerenderWith({ frame: listed });
  act(() => vi.advanceTimersByTime(SHRINK_DELAY_MS));
  expect(view.rowCount()).toBe(14);
  expect(screen.getByText("file 12")).toBeTruthy();
});
