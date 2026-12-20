// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import { useSessions } from "../../hooks/useSessions";
import { setServerDown } from "../../lib/connectionState";
import { TopBar } from "../TopBar";
import { PanelsSettings } from "../settings/PanelsSettings";
import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";

afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  setServerDown(false);
});

type TopBarOverrides = {
  onToggleSidebar?: () => void;
  needsYouCount?: number;
};

function topBarProps(overrides: TopBarOverrides = {}) {
  return {
    activeWorkspace: undefined,
    activeSession: null,
    onToggleSidebar: overrides.onToggleSidebar ?? vi.fn(),
    onOpenPalette: vi.fn(),
    paneIds: ["diff", "terminal"],
    paneDescriptor: (id: string) => ({ title: id, icon: (() => null) as never }),
    isPaneOpen: () => true,
    onTogglePane: vi.fn(),
    needsYouCount: overrides.needsYouCount ?? 0,
    isDevBuild: false,
    appMenu: [],
    onGoDashboard: vi.fn(),
    sidebarColumnVisible: false,
    rightColumnVisible: false,
  };
}

describe("TopBar", () => {
  it("replaces the sidebar toggle and dashboard link with an All Sessions button in focus mode", () => {
    const onToggleSidebar = vi.fn();
    const onExitFocusMode = vi.fn();
    const { getByRole, queryByRole } = render(
      <TopBar {...topBarProps({ onToggleSidebar, needsYouCount: 1 })} onExitFocusMode={onExitFocusMode} />,
      { wrapper: MemoryRouter },
    );
    expect(queryByRole("button", { name: /Toggle sidebar/ })).toBeNull();
    expect(queryByRole("button", { name: "Go to dashboard" })).toBeNull();
    // The button is the only left control, and its visible label names what it brings back.
    const exit = getByRole("button", { name: "All Sessions, 1 needs you" });
    expect(exit.textContent).toContain("All Sessions");
    expect(exit.closest("header")!.querySelector('img[src="/icon-192.png"]')).toBeNull();
    fireEvent.click(exit);
    expect(onExitFocusMode).toHaveBeenCalledTimes(1);
    expect(onToggleSidebar).not.toHaveBeenCalled();
  });

  it("drops the number, its label and its announcement while sidebar counts are switched off in Settings", () => {
    const { getByRole, getByTestId, queryByTestId } = render(
      <>
        <TopBar {...topBarProps({ needsYouCount: 3 })} phoneFloating />
        <PanelsSettings />
      </>,
      { wrapper: MemoryRouter },
    );
    const live = getByTestId("topbar-attention-live-region");
    const counts = getByRole("checkbox", { name: /Show counts in the sidebar/ });
    expect(getByTestId("topbar-needs-you-badge").textContent).toBe("3");
    expect(live.textContent).toBe("3 need you");

    fireEvent.click(counts);
    expect(queryByTestId("topbar-needs-you-badge")).toBeNull();
    expect(getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
    expect(getByRole("button", { name: "Show sessions" }).textContent).toBe("");
    expect(live.textContent).toBe("");

    fireEvent.click(counts);
    expect(getByRole("button", { name: "Show sessions, 3 need you" }).textContent).toBe("3");
  });
});

describe("polling connectivity consumer", () => {
  it("says the Daemon is unreachable on an unanswered first poll, then clears it when the replacement succeeds", async () => {
    vi.useFakeTimers();
    const signals: AbortSignal[] = [];
    vi.stubGlobal(
      "fetch",
      vi
        .fn(
          (_url, init?: RequestInit) =>
            new Promise<Response>((_resolve, reject) => {
              signals.push(init!.signal as AbortSignal);
              init!.signal!.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), {
                once: true,
              });
            }),
        )
        .mockImplementationOnce(
          (_url, init?: RequestInit) =>
            new Promise<Response>((_resolve, reject) => {
              signals.push(init!.signal as AbortSignal);
              init!.signal!.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), {
                once: true,
              });
            }),
        )
        .mockImplementationOnce(
          async () =>
            new Response(JSON.stringify({ sessions: [], workspace_ordering: [] }), {
              headers: { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "1" },
            }),
        ),
    );
    // The app's one statement of it: the Daemon banner, which the header no longer repeats.
    function Header() {
      useSessions();
      const connection = useConnectionBanner();
      return connection === "down" ? <DisconnectBanner state="down" onRetry={() => {}} /> : null;
    }
    const view = render(
      <MemoryRouter>
        <Header />
      </MemoryRouter>,
    );
    const down = () => view.queryByText("Daemon unreachable. Reconnecting…");
    expect(down()).toBeNull();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15000);
    });
    expect(signals[0]!.aborted).toBe(true);
    expect(down()).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(down()).toBeNull();
  });
});
