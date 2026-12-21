// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";
import { setAuthLockout, useAuthLockout } from "./connectionState";

afterEach(() => {
  setAuthLockout(null);
  cleanup();
  vi.useRealTimers();
});

describe("auth lockout", () => {
  it("expires after Retry-After", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => useAuthLockout());

    act(() => setAuthLockout({ message: "Too many failed attempts.", retryAfterSecs: 2 }));
    expect(result.current).toEqual({ message: "Too many failed attempts.", retryAfterSecs: 2 });

    act(() => void vi.advanceTimersByTime(1_999));
    expect(result.current).not.toBeNull();

    act(() => void vi.advanceTimersByTime(1));
    expect(result.current).toBeNull();
  });

  it("clears the previous expiry timer when cleared or replaced", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => useAuthLockout());

    act(() => setAuthLockout({ message: "first", retryAfterSecs: 1 }));
    act(() => setAuthLockout(null));
    act(() => setAuthLockout({ message: "second", retryAfterSecs: 5 }));

    act(() => void vi.advanceTimersByTime(1_000));
    expect(result.current?.message).toBe("second");

    act(() => void vi.advanceTimersByTime(4_000));
    expect(result.current).toBeNull();
  });
});
