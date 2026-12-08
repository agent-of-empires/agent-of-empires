// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";

import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";
import { setServerDown } from "../../lib/connectionState";

const subscriptions = vi.hoisted(() => ({ active: 0 }));
vi.mock("../../lib/connectionState", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/connectionState")>();
  return {
    ...actual,
    onServerDownChange: (fn: (down: boolean) => void) => {
      subscriptions.active++;
      const unsubscribe = actual.onServerDownChange(fn);
      return () => {
        subscriptions.active--;
        return unsubscribe();
      };
    },
  };
});

beforeEach(() => {
  vi.useFakeTimers();
  setServerDown(false);
});
afterEach(() => {
  setServerDown(false);
  vi.useRealTimers();
});

function Banner(props: { onRetry?: () => void; onOnline?: () => void }) {
  const state = useConnectionBanner();
  return state && <DisconnectBanner state={state} {...props} />;
}

describe("DisconnectBanner", () => {
  it("alerts while the server is down, then flashes Reconnected and auto-dismisses after 3s", () => {
    const { container } = render(<Banner />);
    expect(container.firstChild).toBeNull();
    act(() => setServerDown(true));
    expect(screen.getByText("Daemon unreachable. Reconnecting…")).toBeTruthy();
    act(() => setServerDown(false));

    const status = screen.getByRole("status");
    expect(status.textContent).toContain("Reconnected");

    act(() => vi.advanceTimersByTime(3000));
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("keeps the down alert when the server drops again mid-flash, then gives a full new flash", () => {
    render(<Banner />);
    act(() => setServerDown(true));
    act(() => setServerDown(false));
    expect(screen.getByRole("status")).toBeTruthy();

    act(() => vi.advanceTimersByTime(1000));
    act(() => setServerDown(true));
    expect(screen.getByRole("alert")).toBeTruthy();
    expect(screen.queryByRole("status")).toBeNull();

    // Past the first flash's original 3s deadline.
    act(() => vi.advanceTimersByTime(2500));
    expect(screen.getByRole("alert")).toBeTruthy();
    expect(screen.queryByRole("status")).toBeNull();

    act(() => setServerDown(false));
    expect(screen.getByRole("status")).toBeTruthy();
    act(() => vi.advanceTimersByTime(2999));
    expect(screen.getByRole("status")).toBeTruthy();
    act(() => vi.advanceTimersByTime(1));
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("Try again retries in place and never reloads", () => {
    try {
      const reload = vi.fn();
      const onRetry = vi.fn();
      vi.spyOn(window, "location", "get").mockReturnValue({ ...window.location, reload });
      render(<Banner onRetry={onRetry} />);
      act(() => setServerDown(true));
      act(() => screen.getByRole("button", { name: "Try again" }).click());
      expect(onRetry).toHaveBeenCalledOnce();
      expect(reload).not.toHaveBeenCalled();
    } finally {
      vi.restoreAllMocks();
    }
  });

  it("names a lost network live, and retries once when it returns", () => {
    try {
      let online = true;
      vi.spyOn(navigator, "onLine", "get").mockImplementation(() => online);
      const onOnline = vi.fn();
      render(<Banner onOnline={onOnline} />);
      act(() => setServerDown(true));
      expect(screen.getByRole("alert").textContent).toContain("Daemon unreachable. Reconnecting…");

      online = false;
      act(() => window.dispatchEvent(new Event("offline")));
      expect(screen.getByRole("alert").textContent).toContain("Offline. Reconnecting…");
      expect(onOnline).not.toHaveBeenCalled();

      online = true;
      act(() => window.dispatchEvent(new Event("online")));
      expect(screen.getByRole("alert").textContent).toContain("Daemon unreachable. Reconnecting…");
      expect(onOnline).toHaveBeenCalledOnce();
    } finally {
      vi.restoreAllMocks();
    }
  });

  it("releases the flash timer and the subscription on unmount mid-flash", () => {
    const { unmount } = render(<Banner />);
    expect(subscriptions.active).toBe(1);
    act(() => setServerDown(true));
    act(() => setServerDown(false));
    expect(screen.getByRole("status")).toBeTruthy();
    expect(vi.getTimerCount()).toBe(1);

    unmount();

    expect(vi.getTimerCount()).toBe(0);
    expect(subscriptions.active).toBe(0);
  });
});
