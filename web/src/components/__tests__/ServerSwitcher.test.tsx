// @vitest-environment jsdom

import { expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { parseServers, typedAddress } from "../../lib/servers";
import { ServerSwitcher } from "../ServerSwitcher";

const open = (web: object) => {
  render(<ServerSwitcher servers={parseServers({ web })} onManage={() => {}} />);
  fireEvent.click(screen.getByRole("button", { name: /switch server/ }));
  return screen.getAllByRole("menuitemradio").map((row) => row.textContent);
};

it("shows this server's name at whatever address it is opened at, and lists it once", () => {
  const rows = open({ server_name: "Studio", servers: [`Desk=${window.location.origin}`] });
  expect(rows).toEqual([expect.stringContaining("Studio")]);
});

it("calls only the current server This server, and shows http where an address has it", () => {
  const rows = open({ servers: ["work.example.com=https://work.example.com", "Lab=http://192.0.2.7:8080"] });
  expect(rows.map((row) => row?.includes("This server"))).toEqual([true, false, false]);
  expect(rows[2]).toContain("http://192.0.2.7:8080");
});

it.each([
  ["192.0.2.7:8080", "http://192.0.2.7:8080"],
  ["[2001:db8::7]:8080", "http://[2001:db8::7]:8080"],
  ["localhost:8080", "http://localhost:8080"],
  ["work.example.com:8443", "https://work.example.com:8443"],
  ["7.example.com", "https://7.example.com"],
])("reads %s as %s", (typed, address) => expect(typedAddress(typed)).toBe(address));

it("in the phone app, shows the app's name for this server and opens the app's list", () => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
  const app = { serverName: "Studio", openServers: vi.fn(), hasSwitcher: vi.fn() };
  window.aoeApp = app;
  render(<ServerSwitcher servers={parseServers({ web: { server_name: "Desk" } })} />);
  fireEvent.click(screen.getByRole("button", { name: "Studio, switch server" }));
  expect(app.openServers).toHaveBeenCalledOnce();
  expect(screen.queryByRole("menu")).toBeNull();

  app.serverName = "Loft";
  act(() => void window.dispatchEvent(new Event("aoe-app-renamed")));
  expect(screen.getByRole("button").textContent).toContain("Loft");
  expect(app.hasSwitcher).toHaveBeenCalledOnce();

  delete window.aoeApp;
  vi.restoreAllMocks();
});
