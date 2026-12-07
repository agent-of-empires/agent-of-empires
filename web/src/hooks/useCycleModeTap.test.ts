// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { CYCLE_PENDING_MAX_MS, useCycleModeTap } from "./useCycleModeTap";

afterEach(() => vi.useRealTimers());

describe("useCycleModeTap", () => {
  it("holds a sent tap pending until a newer mode arrives, and refetches the list at 1 s and 2.5 s", () => {
    vi.useFakeTimers();
    const refresh = vi.fn();
    const { result } = renderHook(() => useCycleModeTap(refresh));
    act(() => result.current.onSent("s1", "plan mode on"));
    expect(result.current.isPending("s1", "plan mode on")).toBe(true);
    expect(result.current.isPending("s1", "auto mode on")).toBe(false);
    expect(result.current.isPending("s2", "plan mode on")).toBe(false);
    act(() => vi.advanceTimersByTime(999));
    expect(refresh).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    expect(refresh).toHaveBeenCalledTimes(1);
    act(() => vi.advanceTimersByTime(1500));
    expect(refresh).toHaveBeenCalledTimes(2);
  });

  it("stops showing a tap pending after the cap when no newer mode arrives", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => useCycleModeTap(() => {}));
    act(() => result.current.onSent("s1", undefined));
    expect(result.current.isPending("s1", undefined)).toBe(true);
    act(() => vi.advanceTimersByTime(CYCLE_PENDING_MAX_MS));
    expect(result.current.isPending("s1", undefined)).toBe(false);
  });

  it("refetches nothing after unmount", () => {
    vi.useFakeTimers();
    const refresh = vi.fn();
    const { result, unmount } = renderHook(() => useCycleModeTap(refresh));
    act(() => result.current.onSent("s1", "plan mode on"));
    unmount();
    vi.advanceTimersByTime(CYCLE_PENDING_MAX_MS);
    expect(refresh).not.toHaveBeenCalled();
  });
});
