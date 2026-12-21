// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import { useSessions } from "../../hooks/useSessions";
import { setServerDown } from "../../lib/connectionState";
import { TopBar } from "../TopBar";
import { makeSession } from "./fixtures";
import { SidebarCountsShownContext } from "../../lib/sidebarCounts";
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

  it("drops the number, its label and its announcement while sidebar counts are off", () => {
    const bar = (shown: boolean) => (
      <SidebarCountsShownContext.Provider value={shown}>
        <TopBar {...topBarProps({ needsYouCount: 3 })} phoneFloating />
      </SidebarCountsShownContext.Provider>
    );
    const { getByRole, getByTestId, queryByTestId, rerender } = render(bar(true), { wrapper: MemoryRouter });
    const live = getByTestId("topbar-attention-live-region");
    expect(getByTestId("topbar-needs-you-badge").textContent).toBe("3");
    const menu = getByRole("button", { name: "Show sessions, 3 need you" });
    expect(menu.textContent).toBe("3");
    // The unread hue as text fails 4.5:1 in some themes; the lifted token doesn't.
    expect(menu.querySelector("span[aria-hidden]")!.className).toContain("text-status-unread-text");
    expect(live.textContent).toBe("3 need you");

    rerender(bar(false));
    expect(queryByTestId("topbar-needs-you-badge")).toBeNull();
    expect(getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
    expect(getByRole("button", { name: "Show sessions" }).textContent).toBe("");
    expect(live.textContent).toBe("");
  });
});

describe("phone Session header", () => {
  it.each([false, true])("moves its status glyph only without reduced motion (reduced %s)", (reduce) => {
    vi.useFakeTimers();
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({
        matches: reduce && query === "(prefers-reduced-motion: reduce)",
        media: query,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    );
    const session = makeSession({ status: "Running", created_at: new Date().toISOString() });
    const { getByTestId } = render(<TopBar {...topBarProps()} activeSession={session} phoneFloating />, {
      wrapper: MemoryRouter,
    });
    const glyph = () => getByTestId("session-title-status").firstElementChild!.textContent;
    const first = glyph();
    act(() => void vi.advanceTimersByTime(660));
    expect(glyph() === first).toBe(reduce);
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
