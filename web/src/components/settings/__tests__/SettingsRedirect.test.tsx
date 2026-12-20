// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useLocation, useParams } from "react-router-dom";
import { SettingsRedirect } from "../SettingsRedirect";
import { descriptor } from "./fixtures";

const SCHEMA = [
  descriptor({ section: "systemd", field: "enabled", label: "Enabled" }),
  descriptor({ section: "acp", field: "acp_defaults", label: "Agent defaults" }),
  descriptor({ section: "web", field: "mobile_key_bar", label: "Key bar", web_tab: "terminal" }),
  descriptor({ section: "plugin:acme.kit", field: "retries", label: "Retries" }),
];

vi.mock("../../../lib/api", () => ({
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  onSettingsSchemaLoaded: vi.fn(() => () => {}),
}));

afterEach(cleanup);

function At() {
  const location = useLocation();
  return <div data-testid="at">{`${location.pathname}${location.search}`}</div>;
}

function Page({ cityhall }: { cityhall: boolean }) {
  const { tab, plugin } = useParams();
  return (
    <SettingsRedirect tab={plugin ? "plugins" : (tab ?? null)} plugin={plugin ?? null} cityhall={cityhall}>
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
        <Route path="/settings/plugins/:plugin" element={<Page cityhall={cityhall} />} />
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
    [
      "/settings/plugins?field=plugin:acme.kit.retries",
      false,
      "/settings/plugins/acme.kit?field=plugin:acme.kit.retries",
    ],
    [
      "/settings/plugins/acme.other?field=plugin:acme.kit.retries",
      false,
      "/settings/plugins/acme.kit?field=plugin:acme.kit.retries",
    ],
    ["/settings/plugins/acme.kit", false, "/settings/plugins/acme.kit"],
    ["/settings/layout?profile=work", false, "/settings/layout?profile=work"],
    ["/settings", false, "/settings"],
  ])("%s (CityHall %s) settles on %s, keeping its query", async (url, cityhall, expected) => {
    open(url, cityhall);
    await waitFor(() => expect(screen.getByTestId("at").textContent).toBe(expected));
  });
});
