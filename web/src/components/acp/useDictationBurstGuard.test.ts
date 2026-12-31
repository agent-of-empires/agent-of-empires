// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook, act } from "@testing-library/react";

import { DICTATION_BURST_TIMEOUT_MS, useDictationBurstGuard } from "./useDictationBurstGuard";

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function renderGuard() {
  const setText = vi.fn<(s: string) => void>();
  const { result, unmount, rerender } = renderHook(() => useDictationBurstGuard(setText));
  return { setText, result, unmount, rerender };
}

describe("useDictationBurstGuard (#1431)", () => {
  it("buffers the latest value across a burst, suppressing upstream, and flushes it on timeout", () => {
    const { setText, result } = renderGuard();
    for (const [at, value] of [
      [1000, "open"],
      [1100, "open the"],
      [1300, "open the diff viewer"],
    ] as const) {
      act(() => {
        result.current.observeInputType("insertReplacementText", at);
      });
      expect(result.current.shouldSuppressUpstream(value)).toBe(true);
    }
    expect(setText).not.toHaveBeenCalled();
    act(() => {
      vi.advanceTimersByTime(DICTATION_BURST_TIMEOUT_MS + 5);
    });
    expect(setText).toHaveBeenCalledExactlyOnceWith("open the diff viewer");
    expect(result.current.shouldSuppressUpstream("any")).toBe(false);
  });

  it("blur during an active burst flushes the buffer and clears the timer", () => {
    const { setText, result } = renderGuard();
    act(() => {
      result.current.observeInputType("insertReplacementText", 1000);
    });
    result.current.shouldSuppressUpstream("hello");
    act(() => {
      result.current.flushOnBlur();
    });
    expect(setText).toHaveBeenCalledExactlyOnceWith("hello");
    // The timer should be cleared by the flush; advancing past it must
    // not double-fire setText.
    act(() => {
      vi.advanceTimersByTime(DICTATION_BURST_TIMEOUT_MS + 100);
    });
    expect(setText).toHaveBeenCalledTimes(1);
  });

  it("non-replacement input during a burst flushes, exits the burst, and stops suppressing", () => {
    const { setText, result } = renderGuard();
    act(() => {
      result.current.observeInputType("insertReplacementText", 1000);
    });
    result.current.shouldSuppressUpstream("hello");
    act(() => {
      result.current.observeInputType("insertText", 1500);
    });
    expect(setText).toHaveBeenCalledExactlyOnceWith("hello");
    expect(result.current.shouldSuppressUpstream("hello!")).toBe(false);
  });
});
