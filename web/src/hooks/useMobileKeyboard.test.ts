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
    setHeight(h: number) {
      vv.height = h;
    },
    fire(type: string) {
      listeners.get(type)?.forEach((cb) => cb());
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

/** Runs frames until none is requested. */
function drainRaf() {
  for (let i = 0; i < 1000 && rafQueue.size > 0; i++) {
    frameTime += FRAME_MS;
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
});
