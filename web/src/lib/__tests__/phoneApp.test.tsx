// @vitest-environment jsdom
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { setServerDown } from "../connectionState";
import { usePhoneAppPageState } from "../phoneApp";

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
