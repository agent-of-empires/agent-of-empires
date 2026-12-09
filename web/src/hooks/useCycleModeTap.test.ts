// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { CYCLE_PENDING_MAX_MS, useCycleModeTap } from "./useCycleModeTap";

afterEach(() => vi.useRealTimers());

const render = (refresh: () => void = () => {}) =>
  renderHook(({ id, mode }: { id: string; mode?: string }) => useCycleModeTap(refresh, id, mode), {
    initialProps: { id: "s1", mode: "plan mode on" } as { id: string; mode?: string },
  });

describe("useCycleModeTap", () => {
  it("holds a sent tap pending until a newer mode arrives, and refetches the list at 1 s and 2.5 s", () => {
    vi.useFakeTimers();
    const refresh = vi.fn();
    const { result, rerender } = render(refresh);
    act(() => result.current.onSent("s1", "plan mode on"));
    expect(result.current.pending).toBe(true);
    act(() => vi.advanceTimersByTime(999));
    expect(refresh).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    expect(refresh).toHaveBeenCalledTimes(1);
    act(() => vi.advanceTimersByTime(1500));
    expect(refresh).toHaveBeenCalledTimes(2);
    rerender({ id: "s1", mode: "auto mode on" });
    expect(result.current.pending).toBe(false);
  });

  it("keeps a tap completed when the mode returns to the one it was sent at, with no second tap", () => {
    const { result, rerender } = render();
    act(() => result.current.onSent("s1", "plan mode on"));
    rerender({ id: "s1", mode: "auto mode on" });
    rerender({ id: "s1", mode: "plan mode on" });
    expect(result.current.pending).toBe(false);
  });

  it("shows another Session's mode as it is, not as this Session's pending tap", () => {
    const { result, rerender } = render();
    act(() => result.current.onSent("s1", "plan mode on"));
    rerender({ id: "s2", mode: "plan mode on" });
    expect(result.current.pending).toBe(false);
  });

  it("starts no pending tap when no mode was read at tap time, but still refetches the list", () => {
    vi.useFakeTimers();
    const refresh = vi.fn();
    const { result } = renderHook(() => useCycleModeTap(refresh, "s1", undefined));
    act(() => result.current.onSent("s1", undefined));
    expect(result.current.pending).toBe(false);
    act(() => vi.advanceTimersByTime(2500));
    expect(refresh).toHaveBeenCalledTimes(2);
  });

  it("stops showing a tap pending after the cap when no newer mode arrives", () => {
    vi.useFakeTimers();
    const { result } = render();
    act(() => result.current.onSent("s1", "plan mode on"));
    act(() => vi.advanceTimersByTime(CYCLE_PENDING_MAX_MS - 1));
    expect(result.current.pending).toBe(true);
    act(() => vi.advanceTimersByTime(1));
    expect(result.current.pending).toBe(false);
  });

  it("refetches nothing after unmount", () => {
    vi.useFakeTimers();
    const refresh = vi.fn();
    const { result, unmount } = render(refresh);
    act(() => result.current.onSent("s1", "plan mode on"));
    unmount();
    vi.advanceTimersByTime(CYCLE_PENDING_MAX_MS);
    expect(refresh).not.toHaveBeenCalled();
  });
});
