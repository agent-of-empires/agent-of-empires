// @vitest-environment jsdom
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { SessionFileResponse } from "../api";
import { setServerDown } from "../connectionState";
import { installFileEditGuards, setFileDraft } from "../fileEditGuard";
import { usePhoneAppLinks, usePhoneAppPageState } from "../phoneApp";
import { NAVIGATE_EVENT } from "../sessionRoute";

afterEach(() => {
  cleanup();
  setServerDown(false);
  delete window.aoeApp;
  vi.restoreAllMocks();
});

it("tells the phone app what the page shows, once for each change", () => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (iPhone) AoEApp/1");
  const pageIs = vi.fn();
  window.aoeApp = { serverName: "mini", openServers: () => {}, hasSwitcher: () => {}, pageIs };
  const { rerender } = renderHook(({ signedOut }) => usePhoneAppPageState(signedOut), {
    initialProps: { signedOut: false },
  });
  act(() => setServerDown(true));
  act(() => setServerDown(false));
  rerender({ signedOut: true });
  // The sign-in page stays, whatever the server does.
  act(() => setServerDown(true));
  rerender({ signedOut: true });
  act(() => setServerDown(false));
  rerender({ signedOut: false });
  const said = ["connected", "unreachable", "connected", "signed-out", "connected"];
  expect(pageIs.mock.calls.map(([state]) => state)).toEqual(said);
});

it("goes to a tapped notification itself, but leaves to the app what it may not open or would lose something", () => {
  vi.useFakeTimers();
  const went: string[] = [];
  const onNavigate = (event: Event) => went.push((event as CustomEvent<{ path: string }>).detail.path);
  window.addEventListener(NAVIGATE_EVENT, onNavigate);
  const tap = (detail: unknown) => {
    const taken = !window.dispatchEvent(new CustomEvent("aoe-app-open", { cancelable: true, detail }));
    expect(went, "the app gets its answer first").toEqual([]);
    vi.runAllTimers();
    return { taken, went: went.splice(0) };
  };
  const session = `${window.location.origin}/session/s-1`;
  const left = { taken: false, went: [] };
  expect(tap(session), "nobody listens at the sign-in").toEqual(left);

  const { unmount } = renderHook(() => usePhoneAppLinks());
  expect(tap(session)).toEqual({ taken: true, went: ["/session/s-1"] });
  for (const other of ["https://evil.example/session/s-1", `${window.location.origin}//evil.example/x`, "a:b", null]) {
    expect(tap(other), String(other)).toEqual(left);
  }

  // The router asks about a file edit itself.
  installFileEditGuards();
  setFileDraft("s-1 a.txt", { original: {} as SessionFileResponse, text: "b", pendingSave: null });
  expect(tap(session).taken, "a file edit").toBe(true);
  setFileDraft("s-1 a.txt", null);
  const object = (event: Event) => event.preventDefault();
  window.addEventListener("beforeunload", object);
  expect(tap(session), "an unsaved skill").toEqual(left);

  window.removeEventListener("beforeunload", object);
  window.removeEventListener(NAVIGATE_EVENT, onNavigate);
  unmount();
  vi.useRealTimers();
});
