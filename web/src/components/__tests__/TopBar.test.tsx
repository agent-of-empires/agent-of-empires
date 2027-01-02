// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import { useSessions } from "../../hooks/useSessions";
import { setServerDown } from "../../lib/connectionState";
import { TopBar } from "../TopBar";
import type { PhoneNeedsYou } from "../../hooks/useNeedsYouCount";
import { SidebarCountsShownContext } from "../../lib/sidebarCounts";
import { DisconnectBanner } from "../DisconnectBanner";
import { useConnectionBanner } from "../../hooks/useConnectionBanner";
import type { PluginUiEntry } from "../../lib/api";

const { pluginEntriesRef } = vi.hoisted(() => ({ pluginEntriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../../lib/pluginUiContext", async (original) => ({
  ...(await original<typeof import("../../lib/pluginUiContext")>()),
  usePluginUiEntries: () => pluginEntriesRef.current,
}));

afterEach(() => {
  cleanup();
  pluginEntriesRef.current = [];
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  setServerDown(false);
});

type TopBarOverrides = {
  onToggleSidebar?: () => void;
  needsYouCount?: number;
  phoneNeedsYou?: PhoneNeedsYou;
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
    phoneNeedsYou: overrides.phoneNeedsYou ?? { count: 0, text: "0 need you", pageWaits: false },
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

  it("offers search only while no sidebar does", () => {
    const { queryAllByRole, rerender } = render(<TopBar {...topBarProps()} />, { wrapper: MemoryRouter });
    const search = () => queryAllByRole("button", { name: "Open command palette" });
    expect(search()).not.toEqual([]);
    rerender(<TopBar {...topBarProps()} sidebarColumnVisible />);
    expect(search()).toEqual([]);
  });

  it("refreshes phone record links while the menu is closed, in place between the Session's actions", () => {
    const badge = (href: string, text: string, session_id = "s1"): PluginUiEntry => ({
      plugin_id: "gh",
      plugin_name: "GitHub",
      slot: "row-badge",
      id: text,
      session_id,
      payload: { href, text },
    });
    const groups = {
      beforeLinks: [{ label: "Copy branch", onClick: vi.fn() }],
      afterLinks: [{ label: "Pin", onClick: vi.fn() }],
      recordSessionId: "s1",
    };
    const bar = (recordSessionId?: string) => (
      <TopBar
        {...topBarProps()}
        sessionItems={{ ...groups, recordSessionId }}
        appMenu={[{ label: "Help", onClick: vi.fn() }]}
      />
    );
    pluginEntriesRef.current = [badge("https://example.com/old", "Old PR")];
    const view = render(bar("s1"), { wrapper: MemoryRouter });
    pluginEntriesRef.current = [
      badge("https://example.com/new", "New PR"),
      badge("javascript:alert(1)", "Unsafe"),
      badge("https://example.com/other", "Other", "s2"),
    ];
    view.rerender(bar("s1"));
    fireEvent.click(view.getByRole("button", { name: "More options" }));
    const items = view.getAllByRole("menuitem");
    expect(items.map((item) => item.textContent)).toEqual(["Copy branch", "Open New PR in GitHub ↗", "Pin", "Help"]);
    expect(items[1]!.getAttribute("href")).toBe("https://example.com/new");
    expect(items[1]!.getAttribute("target")).toBe("_blank");
    expect(items[1]!.getAttribute("rel")).toContain("noopener");
    // Outside a writable single-pane Session the caller supplies no link scope.
    view.rerender(bar());
    expect(view.queryByRole("menuitem", { name: "Open New PR in GitHub ↗" })).toBeNull();
  });

  it("drops the number, its label and its announcement while sidebar counts are off", () => {
    const bar = (shown: boolean) => (
      <SidebarCountsShownContext.Provider value={shown}>
        <TopBar
          {...topBarProps({
            needsYouCount: 3,
            phoneNeedsYou: { count: 5, text: "3 need you; Desks, 2 need you", pageWaits: true },
          })}
          phoneFloating
        />
      </SidebarCountsShownContext.Provider>
    );
    const { getByRole, getByTestId, queryByTestId, rerender } = render(bar(true), { wrapper: MemoryRouter });
    const live = getByTestId("topbar-attention-live-region");
    expect(getByTestId("topbar-needs-you-badge").textContent).toBe("3");
    // A phone's drawer lists the plugin pages, so its button counts them too.
    const menu = getByRole("button", { name: "Show sessions, 3 need you; Desks, 2 need you" });
    expect(menu.textContent).toBe("5");
    // The waiting hue as text fails 4.5:1 in some themes; the token stepped for the count's own fill doesn't.
    expect(menu.querySelector("span[aria-hidden]")!.className).toContain("text-status-waiting-badge-text");
    expect(menu.className).toContain("text-status-waiting-control-text");
    expect(live.textContent).toBe("3 need you; Desks, 2 need you");

    rerender(bar(false));
    expect(queryByTestId("topbar-needs-you-badge")).toBeNull();
    expect(getByRole("button", { name: "Toggle sidebar" })).toBeTruthy();
    expect(getByRole("button", { name: "Show sessions" }).textContent).toBe("");
    expect(live.textContent).toBe("");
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
