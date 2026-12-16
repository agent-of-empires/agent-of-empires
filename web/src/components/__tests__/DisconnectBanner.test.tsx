// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";

import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";
import { setServerDown } from "../../lib/connectionState";

beforeEach(() => {
  vi.useFakeTimers();
  setServerDown(false);
});
afterEach(() => {
  setServerDown(false);
  vi.useRealTimers();
});

function Banner({ onRetry = () => {} }: { onRetry?: () => void }) {
  const state = useConnectionBanner();
  if (state === "down") return <DisconnectBanner state="down" onRetry={onRetry} />;
  return state && <DisconnectBanner state={state} />;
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
});
