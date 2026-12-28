// @vitest-environment jsdom

import { act, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { Tooltip } from "./Tooltip";

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it("keeps a tooltip its caller opened under its anchor when content above moves the anchor", () => {
  vi.useFakeTimers({ toFake: ["requestAnimationFrame", "cancelAnimationFrame"] });
  let top = 100;
  // jsdom lays nothing out: the bubble is 60 by 20, and the anchor sits at `top`.
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    const tip = this.getAttribute("role") === "tooltip";
    return DOMRect.fromRect(tip ? { width: 60, height: 20 } : { x: 20, y: top, width: 8, height: 8 });
  });
  render(
    <Tooltip text="Inactive" open>
      <span>dot</span>
    </Tooltip>,
  );
  const tip = screen.getByRole("tooltip");
  expect(tip.style.top).toBe("114px");
  top = 300;
  act(() => vi.advanceTimersToNextFrame());
  expect(tip.style.top).toBe("314px");
});
