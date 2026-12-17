// @vitest-environment jsdom
// The opt-in forward-mode scrollbar: the width it reserves and the wheel it forwards.

import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent } from "@testing-library/react";
import { alt, installResizeObserver, liveFrame, renderLiveTerminal } from "./liveTerminalHarness";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({
    settings: { mobileFontSize: 14, desktopFontSize: 14, showForwardScrollbar: true },
    update: vi.fn(),
  }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => false }));
installResizeObserver();

const STRIP = "[data-forward-scrollbar]";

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
});
