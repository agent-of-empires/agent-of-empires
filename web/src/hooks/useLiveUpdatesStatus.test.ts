// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { DELAYED_AFTER_MS, useLiveUpdatesStatus } from "./useLiveUpdatesStatus";

describe("useLiveUpdatesStatus", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  const down = (since: number) => ({ outage: { since, graceFrom: since } });
  const mount = (since: number | null) =>
    renderHook(({ outage }) => useLiveUpdatesStatus(outage), {
      initialProps: since === null ? { outage: null } : down(since),
    });

  it("shows once the stream has been down for the grace, and clears when it is open", () => {
    const view = mount(null);
    view.rerender(down(Date.now()));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS - 1));
    expect(view.result.current.delayed).toBe(false);
    act(() => void vi.advanceTimersByTime(1));
    expect(view.result.current.delayed).toBe(true);
    view.rerender({ outage: null });
    expect(view.result.current.delayed).toBe(false);
  });
});
