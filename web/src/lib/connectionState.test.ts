// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { setAuthLockout, useAuthLockout } from "./connectionState";

afterEach(() => {
  cleanup();
  setAuthLockout(null);
  vi.useRealTimers();
});

describe("setAuthLockout", () => {
  it("clears a rate limit once Retry-After elapses", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => useAuthLockout());
    act(() => setAuthLockout({ message: "Too many failed attempts.", retryAfterSecs: 2 }));
    expect(result.current?.retryAfterSecs).toBe(2);
    act(() => void vi.advanceTimersByTime(1999));
    expect(result.current?.retryAfterSecs).toBe(2);
    act(() => void vi.advanceTimersByTime(1));
    expect(result.current).toBeNull();
  });
});
