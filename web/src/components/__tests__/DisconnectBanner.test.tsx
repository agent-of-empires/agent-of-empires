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

function Banner({ onRetry = () => {}, restarting }: { onRetry?: () => void; restarting?: boolean }) {
  const state = useConnectionBanner();
  if (state === "down") return <DisconnectBanner state="down" onRetry={onRetry} restarting={restarting} />;
  return state && <DisconnectBanner state={state} />;
}

describe("DisconnectBanner", () => {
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

  it.each([
    ["localhost", false],
    ["abc.trycloudflare.com", true],
  ])(
    "a restart on %s says Restarting, then after 30 s points to aoe logs and offers Reload",
    (hostname, quickTunnel) => {
      const reload = vi.fn();
      vi.spyOn(window, "location", "get").mockReturnValue({ ...window.location, hostname, reload });
      try {
        render(<Banner restarting />);
        act(() => setServerDown(true));
        expect(screen.getByRole("alert").textContent).toMatch(/restarting the daemon/i);
        expect(screen.getByRole("alert").textContent).toMatch(/few seconds/i);

        act(() => void vi.advanceTimersByTime(29_999));
        expect(screen.getByRole("alert").textContent).toMatch(/restarting the daemon/i);
        act(() => void vi.advanceTimersByTime(1));
        const text = screen.getByRole("alert").textContent ?? "";
        expect(text).toMatch(/(hasn't|has not) come back/i);
        expect(text).toMatch(/aoe logs/);
        expect(/aoe serve --status/.test(text)).toBe(quickTunnel);
        expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
        act(() => screen.getByRole("button", { name: "Reload" }).click());
        expect(reload).toHaveBeenCalledOnce();
      } finally {
        vi.restoreAllMocks();
      }
    },
  );
});
