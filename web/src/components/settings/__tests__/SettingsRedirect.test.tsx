// @vitest-environment jsdom

import { useEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useLocation, useParams } from "react-router-dom";
import { SettingsRedirect } from "../SettingsRedirect";
import { getSettingsSchema } from "../../../lib/api";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { descriptor } from "./fixtures";

const { listeners } = vi.hoisted(() => ({ listeners: new Set<(s: SettingsFieldDescriptor[]) => void>() }));
const SCHEMA = [
  descriptor({ section: "systemd", field: "enabled", label: "Enabled" }),
  descriptor({ section: "acp", field: "acp_defaults", label: "Agent defaults" }),
  descriptor({ section: "web", field: "mobile_key_bar", label: "Key bar", web_tab: "terminal" }),
];

vi.mock("../../../lib/api", () => ({
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  onSettingsSchemaLoaded: vi.fn((listener: (s: SettingsFieldDescriptor[]) => void) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  }),
}));

afterEach(cleanup);

let mounts = 0;
function At() {
  const location = useLocation();
  useEffect(() => {
    mounts += 1;
  }, []);
  return <div data-testid="at">{`${location.pathname}${location.search}`}</div>;
}

function Page({ cityhall }: { cityhall: boolean }) {
  const { tab } = useParams();
  return (
    <SettingsRedirect tab={tab ?? null} cityhall={cityhall}>
      <At />
    </SettingsRedirect>
  );
}

function open(url: string, cityhall = false) {
  render(
    <MemoryRouter initialEntries={[url]}>
      <Routes>
        <Route path="/settings" element={<Page cityhall={cityhall} />} />
        <Route path="/settings/:tab" element={<Page cityhall={cityhall} />} />
      </Routes>
    </MemoryRouter>,
  );
}

describe("SettingsRedirect", () => {
  it.each([
    ["/settings/session?profile=work", false, "/settings/defaults?profile=work"],
    ["/settings/session?profile=work", true, "/settings/trash?profile=work"],
    [
      "/settings/structured-view?profile=my%20work&field=acp.acp_defaults",
      false,
      "/settings/defaults?profile=my%20work&field=acp.acp_defaults",
    ],
    ["/settings?field=systemd.enabled", false, "/settings/idle-and-sleep?field=systemd.enabled"],
    ["/settings/notifications?field=web.mobile_key_bar", false, "/settings/web-terminal?field=web.mobile_key_bar"],
    ["/settings/layout?profile=work", false, "/settings/layout?profile=work"],
    ["/settings", false, "/settings"],
  ])("%s (CityHall %s) settles on %s, keeping its query", async (url, cityhall, expected) => {
    open(url, cityhall);
    await waitFor(() => expect(screen.getByTestId("at").textContent).toBe(expected));
  });

  it("re-resolves ?field= when a later fetch succeeds after a failed first one", async () => {
    vi.mocked(getSettingsSchema).mockResolvedValueOnce(null);
    open("/settings?field=systemd.enabled");
    await waitFor(() => expect(vi.mocked(getSettingsSchema)).toHaveBeenCalled());
    await act(async () => {});
    expect(screen.getByTestId("at").textContent).toBe("/settings?field=systemd.enabled");
    // SettingsView's Retry succeeds; the shared fetch tells every listener.
    act(() => listeners.forEach((listener) => listener(SCHEMA)));
    await waitFor(() =>
      expect(screen.getByTestId("at").textContent).toBe("/settings/idle-and-sleep?field=systemd.enabled"),
    );
  });

  it("keeps the shown page mounted through a redirect that waits for the schema", async () => {
    mounts = 0;
    open("/settings/notifications?field=web.mobile_key_bar");
    expect(screen.getByTestId("at").textContent).toBe("/settings/notifications?field=web.mobile_key_bar");
    await waitFor(() =>
      expect(screen.getByTestId("at").textContent).toBe("/settings/web-terminal?field=web.mobile_key_bar"),
    );
    expect(mounts).toBe(1);
  });
});
