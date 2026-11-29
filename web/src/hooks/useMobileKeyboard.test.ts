// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useMobileKeyboard } from "./useMobileKeyboard";
import { stubMatchMedia } from "./__tests__/fixtures";

type Listener = (...args: unknown[]) => void;

function stubVisualViewport(initialHeight: number) {
  const listeners = new Map<string, Set<Listener>>();
  const vv = {
    height: initialHeight,
    addEventListener: (type: string, cb: Listener) => {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type)!.add(cb);
    },
    removeEventListener: (type: string, cb: Listener) => {
      listeners.get(type)?.delete(cb);
    },
  };
  Object.defineProperty(window, "visualViewport", {
    configurable: true,
    value: vv,
  });
  return {
    vv,
    setHeight(h: number) {
      vv.height = h;
    },
    fire(type: string) {
      listeners.get(type)?.forEach((cb) => cb());
    },
    listenerCount(type: string) {
      return listeners.get(type)?.size ?? 0;
    },
  };
}

// A 120 Hz display: frame timestamps advance 8 ms each.
const FRAME_MS = 8;
let rafQueue = new Map<number, FrameRequestCallback>();
let rafId = 0;
let frameTime = 0;

beforeEach(() => {
  rafQueue = new Map();
  frameTime = 0;
  vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb: FrameRequestCallback) => {
    rafQueue.set(++rafId, cb);
    return rafId;
  });
  vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id: number) => {
    rafQueue.delete(id);
  });
  Object.defineProperty(window, "innerHeight", { configurable: true, value: 800, writable: true });
  window.scrollTo = vi.fn();
});

afterEach(() => {
  vi.restoreAllMocks();
  // @ts-expect-error cleanup
  delete window.visualViewport;
});

/** Runs frames until none is requested; `beforeFrame` moves the viewport the way an animation does. */
function drainRaf(beforeFrame?: (t: number) => void, maxFrames = 1000) {
  for (let i = 0; i < maxFrames && rafQueue.size > 0; i++) {
    frameTime += FRAME_MS;
    beforeFrame?.(frameTime);
    const frame = [...rafQueue.values()];
    rafQueue.clear();
    for (const cb of frame) cb(frameTime);
  }
}

function focusTextInput() {
  const input = document.createElement("textarea");
  document.body.appendChild(input);
  act(() => input.focus());
  return input;
}

function mountMobile(height = 800) {
  stubMatchMedia(true, "(pointer: coarse)");
  const vp = stubVisualViewport(height);
  const hook = renderHook(() => useMobileKeyboard());
  const resizeTo = (h: number) =>
    act(() => {
      vp.setHeight(h);
      vp.fire("resize");
      drainRaf();
    });
  return { ...hook, vp, resizeTo };
}

describe("useMobileKeyboard", () => {
  it("reports mobile from an initial coarse pointer", () => {
    const { result } = mountMobile();
    expect(result.current).toEqual({ isMobile: true, keyboardOpen: false, keyboardHeight: 0 });
  });

  it("is a no-op on the desktop (fine pointer) path", () => {
    stubMatchMedia(false, "(pointer: coarse)");
    const ctl = stubVisualViewport(800);
    const { result } = renderHook(() => useMobileKeyboard());
    expect(result.current.isMobile).toBe(false);
    expect(ctl.listenerCount("resize") + ctl.listenerCount("scroll")).toBe(0);
  });

  it("measures the keyboard inset, ignores a URL-bar nudge, and closes on dismiss", () => {
    const { result, resizeTo } = mountMobile();
    const input = focusTextInput();
    resizeTo(760);
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    resizeTo(500);
    expect(result.current).toMatchObject({ keyboardOpen: true, keyboardHeight: 300 });
    resizeTo(800);
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    input.remove();
  });

  it("reads closed once nothing editable has focus, whatever height the viewport once reported", () => {
    const { result, vp, resizeTo } = mountMobile();
    const input = focusTextInput();
    resizeTo(500);
    // One reading taller than the layout viewport, as iOS can report mid-transition, raises the baseline.
    resizeTo(920);
    resizeTo(500);
    expect(result.current.keyboardOpen).toBe(true);
    // The dismissal blurs before the viewport settles, with no further event.
    act(() => {
      const start = frameTime;
      input.blur();
      drainRaf((t) => vp.setHeight(Math.min(800, 500 + (t - start) * 2)));
    });
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    // Refocusing (a hardware keyboard, say) at the whole viewport finds no occlusion against the repaired baseline.
    act(() => {
      input.focus();
      drainRaf();
    });
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    input.remove();
  });

  it("follows a dismissal that animates on after the viewport events stop", () => {
    const { result, vp, resizeTo } = mountMobile();
    const input = focusTextInput();
    resizeTo(500);
    expect(result.current.keyboardOpen).toBe(true);
    // One resize starts the dismissal; the keyboard then slides away over 300 ms with no more events.
    act(() => {
      const start = frameTime;
      vp.fire("resize");
      drainRaf((t) => vp.setHeight(Math.min(800, 500 + (t - start))));
    });
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    input.remove();
  });

  it("follows a dismissal sliding under 1 px a frame across the threshold", () => {
    const { result, vp, resizeTo } = mountMobile();
    const input = focusTextInput();
    resizeTo(670);
    expect(result.current.keyboardOpen).toBe(true);
    // 0.75 px a frame at 120 Hz moves about 14 px in the 150 ms window, never 1 px between two frames.
    act(() => {
      const start = frameTime;
      vp.fire("resize");
      drainRaf((t) => vp.setHeight(Math.min(800, 670 + ((t - start) / FRAME_MS) * 0.75)));
    });
    expect(result.current).toMatchObject({ keyboardOpen: false, keyboardHeight: 0 });
    input.remove();
  });

  it("starts polling when a text input gains focus", () => {
    const { result, vp } = mountMobile();
    const input = document.createElement("input");
    document.body.appendChild(input);
    act(() => {
      vp.setHeight(500);
      input.focus();
      drainRaf();
    });
    expect(result.current.keyboardOpen).toBe(true);
    input.remove();
  });

  it("becomes mobile when matchMedia later reports coarse, then clears on leaving", () => {
    const mq = stubMatchMedia(false, "(pointer: coarse)");
    stubVisualViewport(800);
    const { result } = renderHook(() => useMobileKeyboard());
    act(() => mq.set(true));
    expect(result.current.isMobile).toBe(true);
    act(() => mq.set(false));
    expect(result.current).toEqual({ isMobile: false, keyboardOpen: false, keyboardHeight: 0 });
  });

  it("removes all viewport listeners on unmount", () => {
    stubMatchMedia(true, "(pointer: coarse)");
    const docRemove = vi.spyOn(document, "removeEventListener");
    const winRemove = vi.spyOn(window, "removeEventListener");
    const { unmount, vp } = mountMobile();
    expect([vp.listenerCount("resize"), vp.listenerCount("scroll")]).toEqual([1, 1]);
    unmount();
    expect([vp.listenerCount("resize"), vp.listenerCount("scroll")]).toEqual([0, 0]);
    expect(docRemove).toHaveBeenCalledWith("focusin", expect.any(Function));
    expect(winRemove).toHaveBeenCalledWith("orientationchange", expect.any(Function));
    expect(winRemove).toHaveBeenCalledWith("scroll", expect.any(Function));
  });
});
