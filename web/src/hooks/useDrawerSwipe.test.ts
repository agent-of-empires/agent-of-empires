// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useDrawerSwipe, type DrawerSwipeState } from "./useDrawerSwipe";

const ORIGINAL_WIDTH = window.innerWidth;

function setWidth(px: number) {
  Object.defineProperty(window, "innerWidth", { value: px, configurable: true, writable: true });
}

type Point = [x: number, y: number];

function dispatchTouch(type: string, points: Point[], target: EventTarget = window) {
  const ev = new Event(type, { bubbles: true }) as Event & { touches: { clientX: number; clientY: number }[] };
  ev.touches = points.map(([clientX, clientY]) => ({ clientX, clientY }));
  target.dispatchEvent(ev);
}

function swipeMoves(...moves: Point[]) {
  for (const m of moves) dispatchTouch("touchmove", [m]);
}

/** Start a one-finger touch at `start`, then move through `moves`. */
function swipe(start: Point, ...moves: Point[]) {
  dispatchTouch("touchstart", [start]);
  swipeMoves(...moves);
}

const CLOSED: DrawerSwipeState = { sidebarOpen: false, panelsOpen: false, panelsAvailable: true };

function mount() {
  const onAction = vi.fn();
  const hook = renderHook(() => useDrawerSwipe(CLOSED, onAction));
  return { onAction, ...hook };
}

beforeEach(() => setWidth(400));

afterEach(() => {
  setWidth(ORIGINAL_WIDTH);
  vi.restoreAllMocks();
});

describe("useDrawerSwipe", () => {
  it.each<[string, Point, Point[], string | null]>([
    [
      "right swipe from mid-screen",
      [150, 100],
      [
        [200, 100],
        [250, 100],
      ],
      "open-sidebar",
    ],
    [
      "left swipe from mid-screen",
      [250, 100],
      [
        [200, 100],
        [150, 100],
      ],
      "open-panels",
    ],
    ["below the threshold", [150, 100], [[230, 100]], null],
    ["from the left system strip", [8, 100], [[180, 100]], null],
    ["from the right system strip", [392, 100], [[220, 100]], null],
    [
      "vertical drift cancels",
      [150, 100],
      [
        [155, 160],
        [300, 160],
      ],
      null,
    ],
  ])("%s", (_label, start, moves, action) => {
    const { onAction } = mount();
    swipe(start, ...moves);
    if (action) expect(onAction).toHaveBeenCalledExactlyOnceWith(action);
    else expect(onAction).not.toHaveBeenCalled();
  });
});
