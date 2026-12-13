// @vitest-environment jsdom
// The opt-in forward-mode scrollbar: where it appears, the width it reserves, and the wheel it forwards.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent } from "@testing-library/react";
import { alt, installResizeObserver, liveFrame, renderLiveTerminal } from "./liveTerminalHarness";

const state = vi.hoisted(() => ({ coarse: false }));
vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({
    settings: { mobileFontSize: 14, desktopFontSize: 14, showForwardScrollbar: true },
    update: vi.fn(),
  }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => state.coarse }));
installResizeObserver();

const STRIP = "[data-forward-scrollbar]";

beforeEach(() => {
  state.coarse = false;
});
afterEach(() => vi.useRealTimers());

describe("MobileLiveTerminal forward scrollbar", () => {
  it("reserves a strip beside a full-screen mouse app and forwards its notches as wheels", () => {
    const { container, scroller, props } = renderLiveTerminal({ frame: liveFrame({ ...alt }) });
    expect(container.querySelector(STRIP)).not.toBeNull();
    // 6px edge + 18px strip + 2px gap, so no column hides under it.
    expect(scroller.style.right).toBe("26px");

    fireEvent.click(container.querySelector<HTMLElement>("[aria-label='Scroll down']")!);
    fireEvent.click(container.querySelector<HTMLElement>("[aria-label='Scroll up']")!);
    const wheel = props.forwardWheel as ReturnType<typeof vi.fn>;
    // Down then up, SGR-encoded, at pane 0's middle row.
    expect(wheel.mock.calls.map(([up, sgr, , row]) => [up, sgr, row])).toEqual([
      [false, true, 2],
      [true, true, 2],
    ]);
  });

  it("sizes a page to pane 0's rows, not the grid's", () => {
    // The pacer's first burst is a quarter of the backlog: 3 for a 9-notch page, 1 for the 2-row grid's page.
    const { container, props } = renderLiveTerminal({
      frame: liveFrame({ ...alt, pane0: { cols: 80, rows: 10 } }),
    });
    fireEvent.click(container.querySelector<HTMLElement>("[aria-label='Page down']")!);
    expect(props.forwardWheel).toHaveBeenCalledTimes(3);
  });

  it("ends a held arrow when its terminal goes inactive", () => {
    vi.useFakeTimers();
    const { container, props, rerenderWith } = renderLiveTerminal({ frame: liveFrame({ ...alt }) });
    fireEvent.pointerDown(container.querySelector<HTMLElement>("[aria-label='Scroll down']")!, { button: 0 });
    act(() => vi.advanceTimersByTime(400));
    const sent = (props.forwardWheel as ReturnType<typeof vi.fn>).mock.calls.length;
    expect(sent, "held").toBeGreaterThan(0);
    rerenderWith({ active: false });
    rerenderWith({ active: true });
    act(() => vi.advanceTimersByTime(80 * 5));
    expect(props.forwardWheel).toHaveBeenCalledTimes(sent);
  });

  it.each([
    ["a normal-screen app", { frame: liveFrame() }, false],
    ["a read-only view", { frame: liveFrame({ ...alt }), readOnly: true }, false],
    ["a coarse pointer", { frame: liveFrame({ ...alt }) }, true],
  ])("shows no strip and no inset for %s", (_name, over, coarse) => {
    state.coarse = coarse;
    const { container, scroller } = renderLiveTerminal(over);
    expect(container.querySelector(STRIP)).toBeNull();
    expect(scroller.style.right).toBe("");
  });
});
