// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { MemoryRouter, useMatch, useNavigate } from "react-router-dom";
import type { ReactNode } from "react";

import { useFocusMode, useFocusSession } from "./useFocusMode";
import { focusSessionOfUrl } from "../lib/focusMode";
import { loadedFocusSessionId } from "../lib/sessionRoute";

vi.mock("../lib/sessionRoute", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/sessionRoute")>()),
  loadedFocusSessionId: vi.fn(),
}));

const originalLocation = Object.getOwnPropertyDescriptor(window, "location")!;
let replace: ReturnType<typeof vi.fn>;
let reload: ReturnType<typeof vi.fn>;

beforeEach(() => {
  replace = vi.fn();
  reload = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: { ...window.location, replace, reload },
  });
});
afterEach(() => {
  Object.defineProperty(window, "location", originalLocation);
});

/** Renders the hook on `url`, as a document that loaded there. */
function setup(url: string) {
  vi.mocked(loadedFocusSessionId).mockReturnValue(focusSessionOfUrl(url));
  const wrapper = ({ children }: { children: ReactNode }) => (
    <MemoryRouter initialEntries={[url]}>{children}</MemoryRouter>
  );
  return renderHook(
    () => ({
      focus: useFocusMode(useMatch("/session/:sessionId")?.params.sessionId ?? null),
      navigate: useNavigate(),
    }),
    { wrapper },
  );
}

describe("useFocusMode", () => {
  // A router navigation would leave the service worker's `Client.url` on the old mode.
  it("enters and exits by loading a new document in place of this history entry", () => {
    setup("/session/a%20b").result.current.focus.enterFocusMode("a b");
    expect(replace).toHaveBeenLastCalledWith("/session/a%20b?focus=1");

    setup("/session/a%20b?focus=1").result.current.focus.exitFocusMode();
    expect(replace).toHaveBeenLastCalledWith("/session/a%20b");
    expect(replace).toHaveBeenCalledTimes(2);
  });

  // A reload, not `location.replace` to the URL the router already set: with a hash, that would only scroll.
  it("reloads when a router navigation changes the mode, so the service worker sees it", () => {
    const { result } = setup("/session/s1");
    act(() => result.current.navigate("/session/s1?focus=1#turn-3"));
    expect(reload).toHaveBeenCalledTimes(1);

    // Back into a regular entry from a document loaded as a focus window.
    const back = setup("/session/s1?focus=1");
    act(() => back.result.current.navigate("/session/s1"));
    expect(reload).toHaveBeenCalledTimes(2);

    // A session change within the same mode stays a router navigation.
    const regular = setup("/session/s1");
    act(() => regular.result.current.navigate("/session/s2"));
    // So does a same-mode change of query or hash.
    const focused = setup("/session/s1?focus=1");
    act(() => focused.result.current.navigate("/session/s1?focus=1#turn-3"));
    expect(reload).toHaveBeenCalledTimes(2);
    expect(replace).not.toHaveBeenCalled();
  });

  it.each([["/Session/s1?focus=1"], ["/session/s1//?focus=1"], ["/session/a%2Fb?focus=1"], ["/session/%ZZ?focus=1"]])(
    "keeps a document loaded at %s, which the router also routes, without reloading it",
    (url) => {
      expect(setup(url).result.current.focus.focusSessionId).not.toBeNull();
      expect(reload).not.toHaveBeenCalled();
    },
  );
});

describe("useFocusSession", () => {
  type Session = { title: string; branch?: string | null; trashed_at?: string | null };
  const render = (focus: string | null, session: Session | undefined, loaded = true) =>
    renderHook(
      (p: { focus: string | null; session: Session | undefined; loaded: boolean }) =>
        useFocusSession(p.focus, p.session, p.loaded),
      { initialProps: { focus, session, loaded } },
    );

  afterEach(() => {
    document.title = "Agent of Empires";
  });

  it("reports a trashed session, and a deleted one under its last known name", () => {
    const { result, rerender } = render("s1", { title: "Mongols" });
    rerender({ focus: "s1", session: { title: "Mongols", trashed_at: "2026-01-01T00:00:00Z" }, loaded: true });
    expect(result.current).toEqual({ title: "Mongols", gone: "trashed" });

    rerender({ focus: "s1", session: undefined, loaded: true });
    expect(result.current).toEqual({ title: "Mongols", gone: "deleted" });
    expect(document.title).toBe("Mongols");
  });
});
