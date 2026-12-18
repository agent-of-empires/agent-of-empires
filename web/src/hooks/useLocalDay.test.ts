// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { useLocalDay } from "./useLocalDay";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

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

  it("moves its midnight when the zone changed while the tab was hidden", () => {
    const zone = process.env.TZ;
    try {
      process.env.TZ = "UTC";
      vi.useFakeTimers({ now: new Date("2026-12-16T12:00:00Z") });
      const { result } = renderHook(() => useLocalDay());
      process.env.TZ = "Asia/Tokyo";
      vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
      act(() => void document.dispatchEvent(new Event("visibilitychange")));
      const tokyo = result.current;
      expect(tokyo.zone).toBe("Asia/Tokyo");
      // Midnight in Tokyo is 15:00 UTC, nine hours before midnight in UTC.
      act(() => vi.advanceTimersByTime(3 * 3_600_000 + 1_000));
      expect(result.current).not.toBe(tokyo);
    } finally {
      if (zone === undefined) delete process.env.TZ;
      else process.env.TZ = zone;
    }
  });
});
