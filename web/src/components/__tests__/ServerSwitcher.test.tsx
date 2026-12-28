// @vitest-environment jsdom

import { expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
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
