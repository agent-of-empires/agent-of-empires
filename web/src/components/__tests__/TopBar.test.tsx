// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import { useSessions } from "../../hooks/useSessions";
import { setServerDown } from "../../lib/connectionState";
import { TopBar } from "../TopBar";
import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";
import type { SessionResponse, Workspace } from "../../lib/types";

afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  setServerDown(false);
});

type TopBarOverrides = {
  activeWorkspace?: Workspace;
  activeSession?: SessionResponse | null;
  onToggleSidebar?: () => void;
  needsYouCount?: number;
};

function topBarProps(overrides: TopBarOverrides = {}) {
  return {
    activeWorkspace: overrides.activeWorkspace,
    activeSession: overrides.activeSession ?? null,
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

function renderTopBar(overrides: TopBarOverrides = {}) {
  return render(<TopBar {...topBarProps(overrides)} />, { wrapper: MemoryRouter });
}

describe("TopBar", () => {
  it("heads an open session with its project and title, as Claude Code desktop does", () => {
    const workspace = {
      id: "ws-1",
      branch: null,
      projectPath: "/home/user/breadcrumb-repo",
      displayName: "breadcrumb-feature",
      agents: [],
      primaryAgent: "claude",
      status: "idle",
      sessions: [],
    } as unknown as Workspace;
    const { getByTestId, rerender } = renderTopBar({
      activeWorkspace: workspace,
      activeSession: { title: "Fix the cart", project_path: "/home/user/breadcrumb-repo/" } as SessionResponse,
    });
    expect(getByTestId("session-breadcrumb").textContent).toBe("breadcrumb-repo/Fix the cart");
    rerender(<TopBar {...topBarProps({ activeWorkspace: undefined, activeSession: null })} />);
    expect(() => getByTestId("session-breadcrumb")).toThrow();
  });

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
