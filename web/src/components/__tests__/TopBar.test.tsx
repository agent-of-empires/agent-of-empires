// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import { useSessions } from "../../hooks/useSessions";
import { setServerDown } from "../../lib/connectionState";
import { useHeaderPageSlot } from "../../lib/headerSlot";
import { TopBar } from "../TopBar";
import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";
import type { SessionResponse, Workspace } from "../../lib/types";
import type { PluginPage } from "../../lib/api";

const plugin = vi.hoisted(() => ({ pages: null as PluginPage[] | null }));
vi.mock("../../lib/pluginUiContext", async (importActual) => ({
  ...(await importActual<typeof import("../../lib/pluginUiContext")>()),
  usePluginPages: () => plugin.pages,
}));

afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  setServerDown(false);
});

type TopBarOverrides = {
  isDevBuild?: boolean;
  activeWorkspace?: Workspace;
  activeSession?: SessionResponse | null;
  onToggleSidebar?: () => void;
  needsYouCount?: number;
  sidebarColumnVisible?: boolean;
  phoneFloating?: boolean;
  phonePageTitle?: string;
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
    isDevBuild: overrides.isDevBuild ?? false,
    appMenu: [],
    onGoDashboard: vi.fn(),
    sidebarColumnVisible: overrides.sidebarColumnVisible ?? false,
    rightColumnVisible: false,
    phoneFloating: overrides.phoneFloating,
    phonePageTitle: overrides.phonePageTitle,
  };
}

function renderTopBar(overrides: TopBarOverrides = {}) {
  return render(<TopBar {...topBarProps(overrides)} />, { wrapper: MemoryRouter });
}

function SlotProbe() {
  const slot = useHeaderPageSlot();
  return <div data-testid="header-slot-probe">{slot ? "yes" : "no"}</div>;
}

describe("TopBar", () => {
  it("mounts the page slot without a Back button", () => {
    const view = render(
      <>
        <TopBar {...topBarProps()} pageSlot />
        <SlotProbe />
      </>,
      { wrapper: MemoryRouter },
    );
    expect(view.getByTestId("header-slot-probe").textContent).toBe("yes");
    expect(view.queryByRole("button", { name: "Back" })).toBeNull();
    expect(view.getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
  });

  it("shows a phone sidebar page title as a heading pill, and hides it while updates are slow", () => {
    const view = renderTopBar({ phoneFloating: true, phonePageTitle: "Stats" });
    const heading = view.getByRole("heading", { level: 1, name: "Stats" });
    expect(heading.className).toContain("float-control");
    expect(heading.className).toContain("group-has-[[data-live-slow-notice]]/center:hidden");
    expect(view.queryByRole("button", { name: "Stats" })).toBeNull();
    view.unmount();
  });

  it("shows plugin page buttons unless a phone's session drawer lists them", () => {
    plugin.pages = [
      { plugin_id: "acme.kit", id: "board", title: "Board", icon: "kanban", url: "/p", capabilities: [] },
    ];
    try {
      for (const phoneFloating of [false, true]) {
        const view = renderTopBar({ phoneFloating });
        expect(view.queryAllByRole("button", { name: "Board" })).toHaveLength(phoneFloating ? 0 : 1);
        view.unmount();
      }
    } finally {
      plugin.pages = null;
    }
  });

  it("renders the DEV badge only on a debug build", () => {
    const off = renderTopBar({ isDevBuild: false });
    expect(off.queryByLabelText("Debug build")).toBeNull();
    expect(off.queryByText("DEV")).toBeNull();
    off.unmount();
    const { getByText, getByLabelText } = renderTopBar({ isDevBuild: true });
    expect(getByText("DEV")).toBeTruthy();
    expect(getByLabelText("Debug build")).toBeTruthy();
  });

  it("bounds the header-start group: hidden below md, capped above, and hidden on the compact rail", () => {
    const group = (container: HTMLElement) => container.querySelector('[data-testid="topbar-header-start"]');
    const roomy = renderTopBar();
    expect(group(roomy.container)?.className).toMatch(/\bhidden\b.*\bmd:flex\b.*\bmax-w-48\b.*\boverflow-hidden\b/);
    expect(group(roomy.container)?.className).not.toContain("md:hidden");
    roomy.unmount();

    localStorage.setItem("aoe-web-settings", JSON.stringify({ sidebarCompact: true }));
    try {
      const compact = render(<TopBar {...topBarProps()} sidebarColumnVisible />, { wrapper: MemoryRouter });
      expect(group(compact.container)?.className).toContain("md:hidden");
      expect(group(compact.container)?.className).not.toContain("md:flex");
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });

  it("shows the delayed live updates status in the right zone, before the pane buttons, with or without a Session", () => {
    const delayed = { onReconnect: vi.fn(), onDismiss: vi.fn() };
    const empty = render(<TopBar {...topBarProps()} />, { wrapper: MemoryRouter });
    expect(empty.queryByTestId("live-updates-status")).toBeNull();
    empty.rerender(<TopBar {...topBarProps()} liveUpdatesDelayed={delayed} />);
    expect(empty.getByTestId("live-updates-status")).toBeTruthy();
    empty.unmount();

    const workspace = { id: "ws-1", projectPath: "/p", sessions: [] } as unknown as Workspace;
    const open = render(
      <TopBar
        {...topBarProps({
          activeWorkspace: workspace,
          activeSession: { title: "t", project_path: "/p" } as SessionResponse,
        })}
        terminal={{ open: false, onToggle: vi.fn() }}
        liveUpdatesDelayed={delayed}
      />,
      { wrapper: MemoryRouter },
    );
    const status = open.getByTestId("live-updates-status");
    const terminal = open.getByRole("button", { name: "Toggle terminal pane" });
    expect(status.compareDocumentPosition(terminal) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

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

  it("shows the needs-you count on the sidebar toggle only while the sidebar is hidden", () => {
    const zero = renderTopBar({ needsYouCount: 0 });
    expect(zero.queryByTestId("topbar-needs-you-badge")).toBeNull();
    expect(zero.getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
    zero.unmount();

    const shown = renderTopBar({ needsYouCount: 3, sidebarColumnVisible: true });
    expect(shown.queryByTestId("topbar-needs-you-badge")).toBeNull();
    expect(shown.getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
    shown.unmount();

    const onToggleSidebar = vi.fn();
    const { getByTestId, getByRole } = renderTopBar({ needsYouCount: 3, onToggleSidebar });
    expect(getByTestId("topbar-needs-you-badge").textContent).toBe("3");
    expect(getByRole("button", { name: "Toggle sidebar, 3 need you" })).toBeTruthy();
    // The badge nests inside the toggle, so tapping it toggles the sidebar.
    fireEvent.click(getByTestId("topbar-needs-you-badge"));
    expect(onToggleSidebar).toHaveBeenCalledTimes(1);
  });

  it("announces count changes through a persistent live region, including the return to zero", () => {
    const { getByTestId, rerender } = renderTopBar({ needsYouCount: 0 });
    const live = getByTestId("topbar-attention-live-region");
    expect(live.getAttribute("aria-live")).toBe("polite");
    expect(live.textContent).toBe("0 need you");

    rerender(<TopBar {...topBarProps({ needsYouCount: 2 })} />);
    expect(getByTestId("topbar-attention-live-region").textContent).toBe("2 need you");

    // Clearing the last one is a real text mutation (not an empty string), so screen readers announce it too.
    rerender(<TopBar {...topBarProps({ needsYouCount: 0 })} />);
    expect(getByTestId("topbar-attention-live-region").textContent).toBe("0 need you");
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
