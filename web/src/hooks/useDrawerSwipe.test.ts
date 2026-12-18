// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { feedDrawerSwipe, useDrawerSwipe, type DrawerSwipeState } from "./useDrawerSwipe";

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

const CLOSED: DrawerSwipeState = { sidebarOpen: false, panelsOpen: false, panelsAvailable: true, settingsOpen: false };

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

  it.each<[string, string, Point, Point, string | null]>([
    ["a right swipe", "<p></p>", [150, 100], [250, 100], "settings-back"],
    ["a left swipe", "<p></p>", [250, 100], [150, 100], null],
    ["from the system's own back strip", "<p></p>", [20, 100], [250, 100], null],
    ["on a slider", '<input type="range">', [150, 100], [250, 100], null],
    ["under an open dialog", '<p></p><div aria-modal="true"></div>', [150, 100], [250, 100], null],
  ])("in Settings, %s", (_label, html, start, end, action) => {
    document.body.innerHTML = html;
    onTestFinished(() => void (document.body.innerHTML = ""));
    const onAction = vi.fn();
    // A drawer left open before Settings doesn't decide the swipe.
    renderHook(() => useDrawerSwipe({ ...CLOSED, sidebarOpen: true, settingsOpen: true }, onAction));
    dispatchTouch("touchstart", [start], document.body.firstElementChild!);
    swipeMoves(end);
    expect(onAction.mock.calls).toEqual(action ? [[action]] : []);
  });

  it("in Settings, a dialog that opens during the swipe keeps it from going back", () => {
    onTestFinished(() => void (document.body.innerHTML = ""));
    const onAction = vi.fn();
    renderHook(() => useDrawerSwipe({ ...CLOSED, settingsOpen: true }, onAction));
    swipe([150, 100], [180, 100]);
    document.body.innerHTML = '<div aria-modal="true"></div>';
    swipeMoves([250, 100]);
    expect(onAction).not.toHaveBeenCalled();
  });

  it("a cancel snaps a live drag back without the action, and neither a page nor the window ends the other's drag", () => {
    const onAction = vi.fn();
    const onTrack = vi.fn();
    renderHook(() => useDrawerSwipe(CLOSED, onAction, onTrack));
    const page = (phase: "start" | "move" | "cancel", x: number) =>
      feedDrawerSwipe({ phase, x, y: 100, time: 0, roomLeft: false, roomRight: false, selection: false });

    page("start", 150);
    page("move", 320);
    dispatchTouch("touchend", []);
    expect(onTrack).toHaveBeenLastCalledWith(170, false);
    page("cancel", 0);
    expect(onTrack).toHaveBeenLastCalledWith(null, false);

    swipe([150, 100], [320, 100]);
    page("cancel", 0);
    expect(onTrack).toHaveBeenLastCalledWith(170, false);
    dispatchTouch("touchcancel", []);
    expect(onTrack).toHaveBeenLastCalledWith(null, false);
    expect(onAction).not.toHaveBeenCalled();
  });
});
