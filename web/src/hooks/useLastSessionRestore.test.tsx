// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router-dom";
import type { ReactNode } from "react";

import type { PluginPage } from "../lib/api";
import { LAST_SESSION_KEY, useLastSessionRestore } from "./useLastSessionRestore";

type Params = Parameters<typeof useLastSessionRestore>[0];

const DESK = "/plugins/acme.kit/desk";
const deskPage = (over: Partial<PluginPage> = {}): PluginPage => ({
  plugin_id: "acme.kit",
  id: "desk",
  title: "Desk",
  icon: null,
  url: "/plugin-page",
  capabilities: [],
  ...over,
});

const params = (over: Partial<Params> = {}): Params => ({
  activeSessionId: null,
  activePluginPagePath: null,
  sessions: [{ id: "s1" }],
  sessionsLoaded: true,
  trashedCount: 0,
  trashLoaded: false,
  loadTrash: () => {},
  pluginPages: null,
  ...over,
});

function setup(initialEntry: string, initialProps: Params = params()) {
  const wrapper = ({ children }: { children: ReactNode }) => (
    <MemoryRouter initialEntries={[initialEntry]}>{children}</MemoryRouter>
  );
  return renderHook(
    (props: Params) => {
      const location = useLocation();
      const navigate = useNavigate();
      useLastSessionRestore(props);
      return { location, navigate };
    },
    { wrapper, initialProps },
  );
}

function stubStandalone(standalone: boolean) {
  vi.stubGlobal(
    "matchMedia",
    vi.fn((query: string) => ({ matches: query === "(display-mode: standalone)" && standalone, media: query })),
  );
}

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("useLastSessionRestore", () => {
  // Only a standalone PWA cold launch resumes; a browser tab stays on the dashboard.
  it.each([
    [true, "/session/s1"],
    [false, "/"],
  ])("standalone=%s restores a stored session to %s", async (standalone, pathname) => {
    stubStandalone(standalone);
    localStorage.setItem(LAST_SESSION_KEY, "s1");
    const { result } = setup("/");
    await waitFor(() => expect(result.current.location.pathname).toBe(pathname));
  });

  it.each([
    ["nothing", null],
    ["a deleted session", "gone"],
  ])("a launch that stored %s stays on the dashboard when another window opens a session", async (_, saved) => {
    stubStandalone(true);
    if (saved) localStorage.setItem(LAST_SESSION_KEY, saved);
    const { result, rerender } = setup("/");
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBeNull();

    localStorage.setItem(LAST_SESSION_KEY, "s1");
    rerender(params({ sessions: [{ id: "s1" }] }));
    expect(result.current.location.pathname).toBe("/");
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("s1");
  });

  it("a launch that stored nothing keeps what another window stores at that moment", () => {
    stubStandalone(true);
    vi.spyOn(Storage.prototype, "getItem").mockImplementationOnce(() => {
      localStorage.setItem(LAST_SESSION_KEY, "s1");
      return null;
    });
    setup("/");
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("s1");
  });

  it("resolves a stored id that is absent from the list through the trash before dropping it", async () => {
    stubStandalone(true);
    localStorage.setItem(LAST_SESSION_KEY, "trashed");
    const loadTrash = vi.fn();
    const { result, rerender } = setup("/", params({ trashedCount: 2, loadTrash }));
    await waitFor(() => expect(loadTrash).toHaveBeenCalled());
    // Kept, and still on the dashboard, while the lookup is pending.
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("trashed");
    expect(result.current.location.pathname).toBe("/");

    rerender(params({ trashedCount: 2, trashLoaded: true, sessions: [{ id: "s1" }, { id: "trashed" }], loadTrash }));
    await waitFor(() => expect(result.current.location.pathname).toBe("/session/trashed"));
  });

  it.each([
    ["in the list", "s1"],
    ["not in the list", "new"],
  ])("neither opens nor forgets a session %s that another window stores during the trash lookup", (_, other) => {
    stubStandalone(true);
    localStorage.setItem(LAST_SESSION_KEY, "trashed");
    const { result, rerender } = setup("/", params({ trashedCount: 2 }));

    localStorage.setItem(LAST_SESSION_KEY, other);
    rerender(params({ trashedCount: 2, trashLoaded: true, sessions: [{ id: "s1" }, { id: "trashed" }] }));
    expect(result.current.location.pathname).toBe("/");
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe(other);
  });

  it("waits for the plugin list, then restores a stored plugin page", async () => {
    stubStandalone(true);
    localStorage.setItem(LAST_SESSION_KEY, DESK);
    const { result, rerender } = setup("/");
    // Kept, and still on the dashboard, while the list is loading or failing.
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe(DESK);
    expect(result.current.location.pathname).toBe("/");

    rerender(params({ pluginPages: [deskPage()], sessionsLoaded: false }));
    await waitFor(() => expect(result.current.location.pathname).toBe(DESK));
  });

  it.each([
    ["removed", []],
    ["off", [deskPage({ hidden: true })]],
  ])("stays on the dashboard and forgets a stored plugin page that is %s", async (_, pluginPages) => {
    stubStandalone(true);
    localStorage.setItem(LAST_SESSION_KEY, DESK);
    const { result } = setup("/", params({ pluginPages }));
    await waitFor(() => expect(localStorage.getItem(LAST_SESSION_KEY)).toBeNull());
    expect(result.current.location.pathname).toBe("/");
  });

  // Back returns to the entry the app started with, which must not count as a new launch.
  it.each<[string, "/" | -1]>([
    ["opened", "/"],
    ["reached with Back", -1],
  ])("remembers a plugin page over the session in its pane until the dashboard is %s", async (_, to) => {
    stubStandalone(true);
    const pluginPages = [deskPage()];
    const { result, rerender } = setup("/", params({ pluginPages }));
    act(() => result.current.navigate(DESK));
    rerender(params({ pluginPages, activePluginPagePath: DESK, activeSessionId: "s1" }));
    await waitFor(() => expect(localStorage.getItem(LAST_SESSION_KEY)).toBe(DESK));

    act(() => result.current.navigate(to as string));
    rerender(params({ pluginPages }));
    await waitFor(() => expect(localStorage.getItem(LAST_SESSION_KEY)).toBeNull());
    expect(result.current.location.pathname).toBe("/");
  });

  // Such a page's URL still routes, to "Page not found" or to the page itself.
  it.each([
    ["removed", []],
    ["off", [deskPage({ hidden: true })]],
  ])("keeps the remembered session when the URL of a plugin page that is %s is opened", async (_, pluginPages) => {
    localStorage.setItem(LAST_SESSION_KEY, "s1");
    const { rerender } = setup(DESK, params({ activePluginPagePath: DESK }));
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("s1");
    rerender(params({ activePluginPagePath: DESK, pluginPages }));
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("s1");
    // The same URL is remembered once the page is listed.
    rerender(params({ activePluginPagePath: DESK, pluginPages: [deskPage()] }));
    expect(localStorage.getItem(LAST_SESSION_KEY)).toBe(DESK);
  });

  it("does not override a deep link to a session", async () => {
    localStorage.setItem(LAST_SESSION_KEY, "s1");
    const { result } = setup(
      "/session/other",
      params({ activeSessionId: "other", sessions: [{ id: "s1" }, { id: "other" }] }),
    );
    await waitFor(() => expect(localStorage.getItem(LAST_SESSION_KEY)).toBe("other"));
    expect(result.current.location.pathname).toBe("/session/other");
  });
});
