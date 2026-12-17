// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useLocalDay } from "./useLocalDay";

afterEach(() => vi.useRealTimers());

describe("useLocalDay", () => {
  it("changes at local midnight", () => {
    vi.useFakeTimers({ now: new Date(2026, 11, 16, 23, 59, 30) });
    const { result } = renderHook(() => useLocalDay());
    const before = result.current;
    act(() => vi.advanceTimersByTime(29_000));
    expect(result.current).toBe(before);
    act(() => vi.advanceTimersByTime(2_000));
    expect(result.current).not.toBe(before);
  });
});
