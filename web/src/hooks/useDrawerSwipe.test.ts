// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  drawerSwipeAction,
  feedDrawerSwipe,
  subscribeDrawerEngage,
  useDrawerSwipe,
  type DrawerSwipeState,
  type SwipeDirection,
} from "./useDrawerSwipe";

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

/** A 200px-wide `overflow-x: auto` box holding 600px of content, scrolled to `scrollLeft`. */
function horizontalScroller(scrollLeft: number) {
  const el = document.createElement("div");
  el.style.overflowX = "auto";
  Object.defineProperties(el, {
    scrollWidth: { value: 600 },
    clientWidth: { value: 200 },
    scrollLeft: { value: scrollLeft },
  });
  document.body.appendChild(el);
  return el;
}

const CLOSED: DrawerSwipeState = { sidebarOpen: false, panelsOpen: false, panelsAvailable: true };

function mount(state: Partial<DrawerSwipeState> = {}) {
  const onAction = vi.fn();
  const hook = renderHook(() => useDrawerSwipe({ ...CLOSED, ...state }, onAction));
  return { onAction, ...hook };
}

beforeEach(() => setWidth(400));

afterEach(() => {
  setWidth(ORIGINAL_WIDTH);
  vi.restoreAllMocks();
});

describe("drawerSwipeAction", () => {
  it.each<[string, SwipeDirection, Partial<DrawerSwipeState>, ReturnType<typeof drawerSwipeAction>]>([
    ["swipe right opens the left sidebar", "right", {}, "open-sidebar"],
    ["swipe left opens the panels", "left", {}, "open-panels"],
    ["swipe left without a session does nothing", "left", { panelsAvailable: false }, null],
    ["swipe left closes the left sidebar", "left", { sidebarOpen: true }, "close-sidebar"],
    ["swipe right on an open left sidebar does nothing", "right", { sidebarOpen: true }, null],
    ["swipe right closes the panels", "right", { panelsOpen: true }, "close-panels"],
    ["swipe left on open panels does nothing", "left", { panelsOpen: true }, null],
  ])("%s", (_label, dir, state, expected) => {
    expect(drawerSwipeAction(dir, { ...CLOSED, ...state })).toBe(expected);
  });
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

  it.each<[string, number, Point, Point, string | null]>([
    ["left swipe at the scroll start scrolls instead", 0, [300, 100], [150, 100], null],
    ["right swipe at the scroll start opens the sidebar", 0, [150, 100], [300, 100], "open-sidebar"],
    ["right swipe mid-scroll scrolls instead", 200, [150, 100], [300, 100], null],
    ["left swipe at the scroll end opens the panels", 400, [300, 100], [150, 100], "open-panels"],
  ])("inside a horizontal scroller: %s", (_label, scrollLeft, start, end, action) => {
    const el = horizontalScroller(scrollLeft);
    const { onAction } = mount();
    dispatchTouch("touchstart", [start], el);
    dispatchTouch("touchmove", [end], el);
    el.remove();
    if (action) expect(onAction).toHaveBeenCalledExactlyOnceWith(action);
    else expect(onAction).not.toHaveBeenCalled();
  });

  it.each<[string, number, string | null]>([
    ["a quick swipe acts", 100, "close-sidebar"],
    ["a hold before moving is a drag, not a swipe", 150, null],
  ])("%s", (_label, holdMs, action) => {
    const now = vi.spyOn(performance, "now").mockReturnValue(1000);
    const { onAction } = mount({ sidebarOpen: true });
    dispatchTouch("touchstart", [[300, 100]]);
    now.mockReturnValue(1000 + holdMs);
    swipeMoves([280, 100], [200, 100], [150, 100]);
    if (action) expect(onAction).toHaveBeenCalledExactlyOnceWith(action);
    else expect(onAction).not.toHaveBeenCalled();
  });

  it.each([false, true])("preserves text selection active mid-gesture: %s", (midGesture) => {
    const { onAction } = mount();
    const text = document.createTextNode("Selected chat text");
    document.body.appendChild(text);
    const selection = document.getSelection()!;
    const range = document.createRange();
    range.selectNodeContents(text);
    try {
      for (const [start, end] of [
        [150, 300],
        [300, 150],
      ]) {
        selection.removeAllRanges();
        if (midGesture) {
          dispatchTouch("touchstart", [[start, 100]]);
          swipeMoves([(start + end) / 2, 100]);
        }
        selection.addRange(range);
        if (!midGesture) dispatchTouch("touchstart", [[start, 100]]);
        swipeMoves([end, 100]);
        expect(selection.toString()).toBe("Selected chat text");
        expect(onAction).not.toHaveBeenCalled();
        selection.removeAllRanges();
        swipeMoves([end, 100]);
        expect(onAction).not.toHaveBeenCalled();
        dispatchTouch("touchend", []);
      }
      swipe([150, 100], [300, 100]);
      expect(onAction).toHaveBeenCalledExactlyOnceWith("open-sidebar");
    } finally {
      selection.removeAllRanges();
      text.remove();
    }
  });

  it("acts on the latest state without remounting", () => {
    const onAction = vi.fn();
    const { rerender } = renderHook(({ state }) => useDrawerSwipe(state, onAction), {
      initialProps: { state: CLOSED },
    });
    rerender({ state: { ...CLOSED, panelsOpen: true } });
    swipe([150, 100], [300, 100]);
    expect(onAction).toHaveBeenCalledExactlyOnceWith("close-panels");
  });

  it("does nothing on desktop widths", () => {
    setWidth(1024);
    const { onAction } = mount();
    swipe([150, 100], [400, 100]);
    expect(onAction).not.toHaveBeenCalled();
  });

  it("ignores multi-finger gestures, stray moves after touchend, and unmounted hooks", () => {
    const { onAction, unmount } = mount();
    dispatchTouch("touchstart", [
      [150, 100],
      [160, 100],
    ]);
    dispatchTouch("touchmove", [[300, 100]]);
    dispatchTouch("touchstart", [[150, 100]]);
    dispatchTouch("touchend", []);
    dispatchTouch("touchmove", [[300, 100]]);
    unmount();
    swipe([150, 100], [300, 100]);
    expect(onAction).not.toHaveBeenCalled();
  });

  it("blurs the active element before acting, but not when the swipe maps to nothing", () => {
    const input = document.createElement("input");
    document.body.appendChild(input);
    input.focus();
    const blurSpy = vi.spyOn(input, "blur");
    mount({ panelsAvailable: false });
    swipe([250, 100], [100, 100]);
    expect(blurSpy).not.toHaveBeenCalled();
    swipe([100, 100], [250, 100]);
    expect(blurSpy).toHaveBeenCalledTimes(1);
    input.remove();
  });

  it("a forwarded sample opens, follows, yields to scroll room, and dies in the edge strip", () => {
    const onAction = vi.fn();
    const onTrack = vi.fn();
    const engage = vi.fn();
    const stop = subscribeDrawerEngage(engage);
    const { unmount } = renderHook(() => useDrawerSwipe(CLOSED, onAction, onTrack));
    const sample = (phase: "start" | "move" | "end", x: number, roomRight = false) =>
      feedDrawerSwipe({ phase, x, y: 100, time: 0, roomLeft: false, roomRight, selection: false });

    sample("start", 8);
    sample("move", 200);
    expect(onAction).not.toHaveBeenCalled();

    sample("start", 150, true);
    sample("move", 300, true);
    sample("end", 300, true);
    expect(onAction).not.toHaveBeenCalled();

    sample("start", 150);
    sample("move", 210);
    sample("move", 300);
    sample("end", 300);
    expect(onTrack).toHaveBeenCalled();
    expect(onAction).toHaveBeenCalledWith("open-sidebar");
    expect(engage).toHaveBeenCalled();
    stop();
    unmount();
    feedDrawerSwipe({ phase: "start", x: 150, y: 100, time: 0, roomLeft: false, roomRight: false, selection: false });
    feedDrawerSwipe({ phase: "move", x: 300, y: 100, time: 0, roomLeft: false, roomRight: false, selection: false });
    expect(onAction).toHaveBeenCalledOnce();
  });

  it("a new accepted touch settles the drag it replaces", () => {
    const onAction = vi.fn();
    const onTrack = vi.fn();
    renderHook(() => useDrawerSwipe(CLOSED, onAction, onTrack));
    dispatchTouch("touchstart", [[150, 100]]);
    dispatchTouch("touchmove", [[320, 100]]);
    expect(onAction).not.toHaveBeenCalled();
    dispatchTouch("touchstart", [[200, 100]]);
    expect(onTrack).toHaveBeenCalledWith(null, false);
    expect(onAction).toHaveBeenCalledWith("open-sidebar");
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

  it.each<[string, number[], string | null]>([
    ["slow", [0, 100, 200], null],
    ["quick", [0, 10, 15], "open-sidebar"],
  ])("judges a %s forwarded drag by when it happened, not by when its samples arrived", (_label, times, action) => {
    const onAction = vi.fn();
    renderHook(() => useDrawerSwipe(CLOSED, onAction, vi.fn()));
    const feed = (phase: "start" | "move" | "end", x: number, time: number) =>
      feedDrawerSwipe({ phase, x, y: 100, time, roomLeft: false, roomRight: false, selection: false });
    feed("start", 150, times[0]!);
    feed("move", 170, times[1]!);
    feed("move", 180, times[2]!);
    feed("end", 180, times[2]!);
    if (action) expect(onAction).toHaveBeenCalledExactlyOnceWith(action);
    else expect(onAction).not.toHaveBeenCalled();
  });

  it("reads scroll room on an accepted start and not again on the moves", () => {
    const el = horizontalScroller(20);
    const style = window.getComputedStyle.bind(window);
    let calls = 0;
    vi.spyOn(window, "getComputedStyle").mockImplementation((node) => {
      calls += 1;
      return style(node);
    });
    setWidth(1024);
    const desktop = mount();
    dispatchTouch("touchstart", [[150, 100]], el);
    dispatchTouch("touchmove", [[300, 100]], el);
    dispatchTouch("touchmove", [[400, 100]], el);
    expect(calls).toBe(0);
    desktop.unmount();

    setWidth(400);
    calls = 0;
    const phone = mount();
    dispatchTouch("touchstart", [[150, 100]], el);
    const afterStart = calls;
    expect(afterStart).toBeGreaterThan(0);
    dispatchTouch("touchmove", [[220, 100]], el);
    dispatchTouch("touchmove", [[300, 100]], el);
    dispatchTouch("touchmove", [[380, 100]], el);
    expect(calls).toBe(afterStart);
    phone.unmount();
    el.remove();
  });

  it("settles when touchend is delivered to a removed target", () => {
    const el = document.createElement("div");
    document.body.appendChild(el);
    const onAction = vi.fn();
    const onTrack = vi.fn();
    renderHook(() => useDrawerSwipe(CLOSED, onAction, onTrack));
    dispatchTouch("touchstart", [[150, 100]], el);
    dispatchTouch("touchmove", [[320, 100]], el);
    expect(onTrack).toHaveBeenCalledWith(expect.any(Number), false);
    el.remove();
    dispatchTouch("touchend", [], el);
    expect(onTrack).toHaveBeenCalledWith(null, false);
    expect(onAction).toHaveBeenCalledWith("open-sidebar");
  });
});
