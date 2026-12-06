// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { ArrowJoystick } from "../ArrowJoystick";
import {
  JOYSTICK_FAST_REPEAT_MS,
  JOYSTICK_FIRST_REPEAT_MS,
  JOYSTICK_FULL_SPEED_PX,
  JOYSTICK_LONG_PRESS_MS,
  JOYSTICK_SLOW_REPEAT_MS,
  joystickDirection,
  joystickRepeatMs,
  parseJoystickSpot,
  placeJoystick,
  snapJoystickSpot,
} from "../../lib/arrowJoystick";

const RIGHT = "\x1b[C";
const UP = "\x1b[A";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  localStorage.clear();
});

function mount() {
  vi.useFakeTimers();
  const onArrow = vi.fn<(sequence: string) => void>();
  render(<ArrowJoystick onArrow={onArrow} />);
  const pad = screen.getByRole("group", { name: "Arrow keys joystick" });
  const at = (dx: number, dy: number, pointerId = 1) => ({
    pointerId,
    isPrimary: true,
    clientX: 100 + dx,
    clientY: 100 + dy,
  });
  return {
    onArrow,
    down: (pointerId = 1) => fireEvent.pointerDown(pad, at(0, 0, pointerId)),
    move: (dx: number, dy: number, pointerId = 1) => fireEvent.pointerMove(pad, at(dx, dy, pointerId)),
    up: (pointerId = 1) => fireEvent.pointerUp(pad, at(0, 0, pointerId)),
    wait: (ms: number) => act(() => vi.advanceTimersByTime(ms)),
    sent: () => onArrow.mock.calls.map(([s]) => s),
  };
}

describe("joystick math", () => {
  it.each([
    [11, 0, null],
    [-11, 11, null],
    [12, 0, "right"],
    [-20, 5, "left"],
    [5, 20, "down"],
    [8, -30, "up"],
    // A tie goes vertical.
    [20, 20, "down"],
  ])("(%i, %i) points %s", (dx, dy, expected) => {
    expect(joystickDirection(dx, dy)).toBe(expected);
  });

  it.each([
    ["left half", { x: 100, y: 300 }, { side: "left", bottom: 176 }],
    ["exact middle", { x: 195, y: 300 }, { side: "right", bottom: 176 }],
    ["right half, below its floor", { x: 300, y: 476 }, { side: "right", bottom: 60 }],
    ["left half, below the area", { x: 100, y: 700 }, { side: "left", bottom: 8 }],
    ["left half, above the area", { x: 100, y: -50 }, { side: "left", bottom: 444 }],
  ])("snaps a drop on the %s to that side at its height", (_label, center, expected) => {
    expect(snapJoystickSpot(center, { width: 390, height: 500 })).toEqual(expected);
  });

  it.each([
    ["left, at its floor", { side: "left", bottom: 0 }, 500, { left: 8, top: 444 }],
    ["right, above the corner button", { side: "right", bottom: 0 }, 500, { left: 334, top: 392 }],
    ["above the top gap", { side: "left", bottom: 900 }, 500, { left: 8, top: 8 }],
    ["in a box too short for both", { side: "right", bottom: 30 }, 80, { left: 334, top: -28 }],
  ] as const)("places a spot %s", (_label, spot, height, expected) => {
    expect(placeJoystick(spot, { width: 390, height })).toEqual(expected);
  });

  it.each([
    ['{"side":"left","bottom":120}', { side: "left", bottom: 120 }],
    [null, null],
    ["not json", null],
    ["null", null],
    ['{"side":"up","bottom":120}', null],
    ['{"side":"left","bottom":-1}', null],
    ['{"side":"left"}', null],
    ['{"side":"left","bottom":"120"}', null],
  ])("reads %s as a stored spot", (raw, expected) => {
    expect(parseJoystickSpot(raw)).toEqual(expected);
  });

  it("repeats faster with distance, clamped at both ends", () => {
    expect(joystickRepeatMs(0)).toBe(JOYSTICK_SLOW_REPEAT_MS);
    expect(joystickRepeatMs(JOYSTICK_FULL_SPEED_PX * 3)).toBe(JOYSTICK_FAST_REPEAT_MS);
    expect(joystickRepeatMs(36)).toBeLessThan(JOYSTICK_SLOW_REPEAT_MS);
    expect(joystickRepeatMs(36)).toBeGreaterThan(JOYSTICK_FAST_REPEAT_MS);
  });
});

describe("ArrowJoystick", () => {
  it("sends nothing for a tap or a wobble inside the dead zone", () => {
    const j = mount();
    j.down();
    j.move(6, -8);
    j.wait(2000);
    j.up();
    expect(j.onArrow).not.toHaveBeenCalled();
  });

  it("sends once past the dead zone, then repeats faster the further the drag", () => {
    const j = mount();
    j.down();
    j.move(14, 3);
    expect(j.sent()).toEqual([RIGHT]);
    j.wait(JOYSTICK_FIRST_REPEAT_MS - 1);
    expect(j.sent()).toHaveLength(1);
    j.wait(1);
    expect(j.sent()).toHaveLength(2);
    const near = joystickRepeatMs(14);
    j.wait(near);
    expect(j.sent()).toHaveLength(3);

    // Same direction, further out: no extra send, and the next interval uses the new distance.
    j.move(JOYSTICK_FULL_SPEED_PX + 20, 0);
    expect(j.sent()).toHaveLength(3);
    j.wait(near);
    j.wait(5 * JOYSTICK_FAST_REPEAT_MS);
    expect(j.sent()).toEqual(Array(9).fill(RIGHT));
  });

  it("switches axis at once, pauses in the dead zone, and stops on release", () => {
    const j = mount();
    j.down();
    j.move(20, 0);
    j.move(4, -25);
    expect(j.sent()).toEqual([RIGHT, UP]);
    j.wait(JOYSTICK_FIRST_REPEAT_MS);
    expect(j.sent()).toEqual([RIGHT, UP, UP]);

    j.move(2, 2);
    j.wait(2000);
    expect(j.sent()).toHaveLength(3);

    j.move(0, -30);
    expect(j.sent()).toHaveLength(4);
    j.up();
    j.wait(2000);
    expect(j.sent()).toHaveLength(4);
  });

  // iOS can drop a touch's pointerup and pointercancel, such as when a system gesture takes the
  // finger or the PWA is backgrounded mid-hold.
  it.each([
    [
      "the page is hidden",
      () => {
        Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
        fireEvent(document, new Event("visibilitychange"));
        Reflect.deleteProperty(document, "visibilityState");
      },
    ],
    ["the window loses focus", () => fireEvent(window, new Event("blur"))],
    ["the page is hidden for navigation", () => fireEvent(window, new Event("pagehide"))],
    ["the pointer ends off the pad", () => fireEvent.pointerUp(window, { pointerId: 1 })],
    ["the pointer is cancelled off the pad", () => fireEvent.pointerCancel(window, { pointerId: 1 })],
  ])("stops repeating when %s", (_label, endGesture) => {
    const j = mount();
    j.down();
    j.move(30, 0);
    act(endGesture);
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT]);
  });

  it("recovers on the next touch when a gesture never ended", () => {
    const j = mount();
    j.down(1);
    j.move(30, 0);
    // No end event for pointer 1. A new primary pointer means no other touch is down.
    j.down(2);
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT]);
    j.move(0, -30, 2);
    j.up(2);
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT, UP]);
  });

  it("restarts from the new press when a fresh touch reuses the lost pointer's ID", () => {
    const j = mount();
    j.down(1);
    j.move(30, 0);
    // No end event for pointer 1, and the next touch reuses its ID 60px left of the first.
    const pad = screen.getByRole("group", { name: "Arrow keys joystick" });
    fireEvent.pointerDown(pad, { pointerId: 1, isPrimary: true, clientX: 40, clientY: 100 });
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT]);
    // 30px up from the new press, still left of the old origin.
    fireEvent.pointerMove(pad, { pointerId: 1, isPrimary: true, clientX: 40, clientY: 70 });
    j.up(1);
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT, UP]);
  });

  it("a fresh touch anywhere stops a gesture that never ended", () => {
    const j = mount();
    j.down(1);
    j.move(30, 0);
    // No end event for pointer 1; the user taps the terminal instead of the pad.
    fireEvent.pointerDown(document.body, { pointerId: 2, isPrimary: true });
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT]);
  });

  it.each([
    ["a second finger", { pointerId: 2, isPrimary: false }],
    ["a primary pointer of another type", { pointerId: 2, isPrimary: true, pointerType: "mouse" }],
  ])("keeps a held gesture when %s goes down elsewhere", (_label, init) => {
    const j = mount();
    j.down(1);
    j.move(30, 0);
    fireEvent.pointerDown(document.body, init);
    j.wait(JOYSTICK_FIRST_REPEAT_MS);
    expect(j.sent()).toEqual([RIGHT, RIGHT]);
  });

  it("keeps a held gesture through a second finger and that finger's release", () => {
    const j = mount();
    j.down(1);
    j.move(30, 0);
    const pad = screen.getByRole("group", { name: "Arrow keys joystick" });
    fireEvent.pointerDown(pad, { pointerId: 2, isPrimary: false, clientX: 0, clientY: 0 });
    fireEvent.pointerUp(window, { pointerId: 2 });
    j.wait(JOYSTICK_FIRST_REPEAT_MS);
    expect(j.sent()).toEqual([RIGHT, RIGHT]);
  });

  it("stops repeating on unmount", () => {
    const j = mount();
    j.down();
    j.move(30, 0);
    cleanup();
    j.wait(2000);
    expect(j.sent()).toEqual([RIGHT]);
  });

  it("keeps its touches from reaching window listeners such as the sidebar edge swipe", () => {
    const j = mount();
    const onWindowTouch = vi.fn();
    window.addEventListener("touchstart", onWindowTouch);
    window.addEventListener("touchmove", onWindowTouch);
    const pad = screen.getByRole("group", { name: "Arrow keys joystick" });
    fireEvent.touchStart(pad);
    fireEvent.touchMove(pad);
    expect(onWindowTouch).not.toHaveBeenCalled();
    window.removeEventListener("touchstart", onWindowTouch);
    window.removeEventListener("touchmove", onWindowTouch);
    expect(j.onArrow).not.toHaveBeenCalled();
  });
});

describe("ArrowJoystick placement", () => {
  const AREA = { width: 390, height: 500 };
  const KEY = "aoe-arrow-joystick-spot";

  function mountPlaced(stored?: string) {
    if (stored !== undefined) localStorage.setItem(KEY, stored);
    vi.useFakeTimers();
    let resize: (height: number) => void = () => {};
    vi.stubGlobal(
      "ResizeObserver",
      class {
        cb: ResizeObserverCallback;
        constructor(cb: ResizeObserverCallback) {
          this.cb = cb;
        }
        observe() {
          resize = (height) =>
            this.cb([{ contentRect: { width: AREA.width, height } } as ResizeObserverEntry], this as never);
          resize(AREA.height);
        }
        disconnect() {}
      },
    );
    const onArrow = vi.fn<(sequence: string) => void>();
    const { container } = render(<ArrowJoystick onArrow={onArrow} />);
    container.getBoundingClientRect = () => ({ left: 0, top: 0, ...AREA }) as DOMRect;
    const pad = screen.getByRole("group", { name: "Arrow keys joystick" });
    const place = () => ({ left: parseFloat(pad.style.left), top: parseFloat(pad.style.top) });
    pad.getBoundingClientRect = () => ({ ...place(), width: 48, height: 48 }) as DOMRect;
    const at = (x: number, y: number) => ({ pointerId: 1, isPrimary: true, clientX: x, clientY: y });
    const centre = () => ({ x: place().left + 24, y: place().top + 24 });
    return {
      pad,
      place,
      onArrow,
      down: () => fireEvent.pointerDown(pad, at(centre().x, centre().y)),
      move: (x: number, y: number) => fireEvent.pointerMove(pad, at(x, y)),
      up: (x: number, y: number) => fireEvent.pointerUp(pad, at(x, y)),
      wait: (ms: number) => act(() => vi.advanceTimersByTime(ms)),
      resize: (height: number) => act(() => resize(height)),
    };
  }

  it("a long-press picks the pad up, and it then moves without sending arrows", () => {
    const j = mountPlaced();
    expect(j.place()).toEqual({ left: 334, top: 392 });
    j.down();
    j.wait(JOYSTICK_LONG_PRESS_MS - 1);
    expect(j.pad.dataset.moving).toBeUndefined();
    j.wait(1);
    expect(j.pad.dataset.moving).toBe("true");
    j.move(60, 200);
    j.wait(2000);
    expect(j.place()).toEqual({ left: 36, top: 176 });
    expect(j.onArrow).not.toHaveBeenCalled();
  });

  it("a pad being moved stays inside an area that shrinks mid-move", () => {
    const j = mountPlaced();
    j.down();
    j.wait(JOYSTICK_LONG_PRESS_MS);
    expect(j.place()).toEqual({ left: 334, top: 392 });
    j.resize(300);
    expect(j.place()).toEqual({ left: 334, top: 252 });
    j.move(-100, 900);
    expect(j.place()).toEqual({ left: 0, top: 252 });
  });

  it("on release it snaps to the nearer side at the dropped height, and remembers it", () => {
    const j = mountPlaced();
    j.down();
    j.wait(JOYSTICK_LONG_PRESS_MS);
    j.move(60, 200);
    j.up(60, 200);
    expect(j.pad.dataset.moving).toBeUndefined();
    expect(j.place()).toEqual({ left: 8, top: 176 });
    expect(JSON.parse(localStorage.getItem(KEY)!)).toEqual({ side: "left", bottom: 276 });
  });

  it("a pad moved in one terminal moves the other mounted pad too", () => {
    const j = mountPlaced();
    const other = within(render(<ArrowJoystick onArrow={vi.fn()} />).container).getByRole("group", {
      name: "Arrow keys joystick",
    });
    const otherPlace = () => ({ left: parseFloat(other.style.left), top: parseFloat(other.style.top) });
    expect(otherPlace()).toEqual({ left: 334, top: 392 });
    j.down();
    j.wait(JOYSTICK_LONG_PRESS_MS);
    j.move(60, 200);
    j.up(60, 200);
    expect(otherPlace()).toEqual({ left: 8, top: 176 });
  });

  it("a drag past the dead zone before the long-press sends arrows and never picks the pad up", () => {
    const j = mountPlaced();
    j.down();
    j.move(358 + 30, 416);
    j.wait(JOYSTICK_LONG_PRESS_MS * 2);
    expect(j.pad.dataset.moving).toBeUndefined();
    expect(j.onArrow.mock.calls[0]).toEqual([RIGHT]);
    j.up(358 + 30, 416);
    expect(j.place()).toEqual({ left: 334, top: 392 });
    expect(localStorage.getItem(KEY)).toBeNull();
  });

  it.each([
    ["a stored spot", '{"side":"left","bottom":200}', { left: 8, top: 252 }],
    ["the default for a broken one", "{broken", { left: 334, top: 392 }],
  ])("starts at %s", (_label, stored, expected) => {
    expect(mountPlaced(stored).place()).toEqual(expected);
  });

  it("a move that ends without a release still snaps", () => {
    const j = mountPlaced();
    j.down();
    j.wait(JOYSTICK_LONG_PRESS_MS);
    j.move(60, 200);
    act(() => void fireEvent(window, new Event("blur")));
    expect(j.pad.dataset.moving).toBeUndefined();
    expect(j.place()).toEqual({ left: 8, top: 176 });
  });

  it("stays inside a shrinking terminal area and returns when there is room, keeping the stored spot", () => {
    const j = mountPlaced('{"side":"left","bottom":400}');
    expect(j.place()).toEqual({ left: 8, top: 52 });
    j.resize(300);
    expect(j.place()).toEqual({ left: 8, top: 8 });
    j.resize(500);
    expect(j.place()).toEqual({ left: 8, top: 52 });
    expect(localStorage.getItem(KEY)).toBe('{"side":"left","bottom":400}');
  });
});
