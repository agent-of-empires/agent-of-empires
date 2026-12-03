// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setServerDown } from "../lib/connectionState";
import { DELAYED_AFTER_MS, liveUpdatesState, useLiveUpdatesStatus } from "./useLiveUpdatesStatus";

describe("liveUpdatesState", () => {
  it.each<[string, boolean, boolean, boolean, "delayed" | "none"]>([
    ["open or within the grace", false, false, false, "none"],
    ["closed past the grace", true, false, false, "delayed"],
    ["past the grace, Daemon unreachable", true, true, false, "none"],
    ["past the grace, dismissed", true, false, true, "none"],
  ])("%s", (_label, overdue, serverDown, dismissed, expected) => {
    expect(liveUpdatesState({ overdue, serverDown, dismissed })).toBe(expected);
  });
});

describe("useLiveUpdatesStatus", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => {
    setServerDown(false);
    vi.useRealTimers();
  });

  const down = (since: number, graceFrom = since) => ({ outage: { since, graceFrom } });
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

  it("shows when the grace timer fires a millisecond early by Date.now()", () => {
    const view = mount(Date.now());
    vi.setSystemTime(Date.now() - 1);
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    expect(view.result.current.delayed).toBe(true);
  });

  it("Dismiss hides this episode only; the next drop shows it again", () => {
    const view = mount(Date.now());
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    act(() => view.result.current.dismiss());
    expect(view.result.current.delayed).toBe(false);
    act(() => void vi.advanceTimersByTime(60_000));
    expect(view.result.current.delayed).toBe(false);
    view.rerender({ outage: null });
    view.rerender(down(Date.now()));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    expect(view.result.current.delayed).toBe(true);
  });

  it("a restarted grace waits again, and a Dismiss holds through it for the same outage", () => {
    const since = Date.now();
    const view = mount(since);
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    view.rerender(down(since, Date.now()));
    expect(view.result.current.delayed).toBe(false);
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    expect(view.result.current.delayed).toBe(true);
    act(() => view.result.current.dismiss());
    view.rerender(down(since, Date.now()));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    expect(view.result.current.delayed).toBe(false);
  });

  it("leaves an unreachable Daemon to its banner", () => {
    const view = mount(Date.now());
    act(() => setServerDown(true));
    act(() => void vi.advanceTimersByTime(60_000));
    expect(view.result.current.delayed).toBe(false);
  });
});
