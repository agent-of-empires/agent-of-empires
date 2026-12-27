// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { fetchSettings, updateSettings } from "../../../lib/api";
import { SettingsPageContext } from "../../../lib/settingRow";
import { onServersSaved, readServers } from "../../../lib/servers";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { ServersWidget } from "../ServersWidget";

vi.mock("../../../lib/api", async (original) => ({
  ...(await original<object>()),
  fetchSettings: vi.fn(),
  updateSettings: vi.fn(),
}));

const WORK = "Work=https://work.example.com";
const LAB = "Lab=https://lab.example.com";

/** What the Daemon has by now, which this window may not have read. */
const daemonHas = (...servers: string[]) => vi.mocked(fetchSettings).mockResolvedValue({ web: { servers } });
beforeEach(() => void daemonHas(WORK));
beforeEach(() => void vi.mocked(updateSettings).mockReset().mockResolvedValue("rejected"));
const saved = () => vi.mocked(updateSettings).mock.calls.map(([patch]) => (patch.web as { servers: string[] }).servers);

const save = vi.fn((_value: unknown, _field?: string) => Promise.resolve(false));
beforeEach(() => void save.mockClear());

const widget = (value: string[], server_name = "") => (
  <ServersWidget
    descriptor={{} as SettingsFieldDescriptor}
    row={{ labelId: "l", controlId: "c" }}
    value={value}
    values={{ server_name }}
    save={save}
  />
);
const mount = (value: string[] = [WORK]) => render(widget(value));

async function add(name: string, address: string) {
  if (!screen.queryByRole("dialog")) fireEvent.click(screen.getByRole("button", { name: "Add server" }));
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: name } });
  fireEvent.change(screen.getByLabelText("Address"), { target: { value: address } });
  fireEvent.submit(screen.getByLabelText("Address").closest("form")!);
  return (await screen.findByRole("alert")).textContent;
}

it("saves a pasted access link as its address alone and keeps what was typed when the save is refused", async () => {
  mount([WORK, "Broken=javascript:alert(1)"]);
  expect(screen.queryByText("Broken")).toBeNull();
  expect(await add("Mac mini", "https://mini.example.com/?token=secret")).toContain("Not saved");
  expect(saved()).toEqual([[WORK, "Mac mini=https://mini.example.com"]]);
  expect(screen.getByLabelText<HTMLInputElement>("Name").value).toBe("Mac mini");
});

it("refuses another port of a host name the Daemon knows by now, this page's included", async () => {
  daemonHas(WORK, LAB);
  mount([WORK]);
  expect(await add("Second", "lab.example.com:8443")).toContain("Lab already uses the host name");
  expect(await add("Second", `${window.location.hostname}:9999`)).toContain("This server already uses the host name");
  expect(saved()).toEqual([]);
});

it("keeps a server another window added when one is removed", async () => {
  daemonHas(WORK, LAB, "New=https://new.example.com");
  mount([WORK, LAB]);
  fireEvent.click(screen.getByRole("button", { name: "Remove Work" }));
  await waitFor(() => expect(saved()).toEqual([[LAB, "New=https://new.example.com"]]));
});

it("sends an unconfirmed removal again before the next one, so neither server comes back", async () => {
  daemonHas(WORK, LAB);
  // The first save never arrives; later ones do.
  vi.mocked(updateSettings)
    .mockResolvedValueOnce("uncertain")
    .mockImplementation(async (patch) => {
      daemonHas(...(patch.web as { servers: string[] }).servers);
      return "committed";
    });
  mount([WORK, LAB]);
  fireEvent.click(screen.getByRole("button", { name: "Remove Work" }));
  fireEvent.click(screen.getByRole("button", { name: "Remove Lab" }));
  await waitFor(() => expect(saved()).toEqual([[LAB], [LAB], []]));
});

it("says an unconfirmed save is unconfirmed, and tells the sidebar once a second press has confirmed it", async () => {
  vi.mocked(updateSettings).mockResolvedValue("uncertain");
  mount();
  expect(await add("Lab", "lab.example.com")).toContain("Could not confirm the save");
  daemonHas(WORK, LAB);
  vi.mocked(updateSettings).mockResolvedValue("committed");
  const listed = vi.fn();
  onServersSaved(listed);
  fireEvent.submit(screen.getByLabelText("Address").closest("form")!);
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(saved().at(-1)).toEqual([WORK, LAB]);
  expect(listed).toHaveBeenCalledExactlyOnceWith(readServers([WORK, LAB]));
});

it("frees the form when the Daemon doesn't answer in time", async () => {
  const limit = new AbortController();
  vi.spyOn(AbortSignal, "timeout").mockReturnValueOnce(limit.signal);
  vi.mocked(fetchSettings).mockImplementation(
    (_profile, signal) => new Promise((resolve) => signal?.addEventListener("abort", () => resolve(null))),
  );
  mount();
  const alert = add("Lab", "lab.example.com");
  await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
  limit.abort();
  expect(await alert).toContain("Not saved");
  expect(screen.getByRole<HTMLButtonElement>("button", { name: "Cancel" }).disabled).toBe(false);
});

it("lists the servers without a way to change them on a read-only server", () => {
  render(
    <SettingsPageContext value={{ profilePage: false, allWeb: false, readOnly: true, trackSave: (run) => run() }}>
      {widget([WORK])}
    </SettingsPageContext>,
  );
  expect(screen.getByText("Work")).toBeTruthy();
  expect(screen.queryAllByRole("button")).toEqual([]);
});

it("saves this server's name apart from the list", () => {
  mount();
  fireEvent.click(screen.getByRole("button", { name: "Name this server" }));
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Studio" } });
  fireEvent.submit(screen.getByLabelText("Name").closest("form")!);
  expect(save).toHaveBeenCalledWith("Studio", "server_name");
});

it.each(["Name this server", "Add server"])("gives the focus back to %s after Cancel", (name) => {
  mount();
  const button = screen.getByRole("button", { name });
  fireEvent.click(button);
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(document.activeElement).toBe(button);
});

it("gives the focus to Add server after Cancel when a refused name replaced the button that opened the form", () => {
  const { rerender } = mount();
  fireEvent.click(screen.getByRole("button", { name: "Name this server" }));
  // The page shows the name while it is being saved, then takes it back.
  rerender(widget([WORK], "Studio"));
  rerender(widget([WORK]));
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Add server" }));
});
