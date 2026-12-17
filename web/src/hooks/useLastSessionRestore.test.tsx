// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import type { ReactNode } from "react";

import { LAST_SESSION_KEY, useLastSessionRestore } from "./useLastSessionRestore";

type Params = {
  activeSessionId: string | null;
  sessions: readonly { id: string }[];
  sessionsLoaded: boolean;
  trashedCount: number;
  trashLoaded: boolean;
  loadTrash: () => void;
};

const params = (over: Partial<Params> = {}): Params => ({
  activeSessionId: null,
  sessions: [{ id: "s1" }],
  sessionsLoaded: true,
  trashedCount: 0,
  trashLoaded: false,
  loadTrash: () => {},
  ...over,
});

function setup(initialEntry: string, initialProps: Params = params()) {
  const wrapper = ({ children }: { children: ReactNode }) => (
    <MemoryRouter initialEntries={[initialEntry]}>{children}</MemoryRouter>
  );
  return renderHook(
    (props: Params) => {
      const location = useLocation();
      useLastSessionRestore(props);
      return { location };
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
