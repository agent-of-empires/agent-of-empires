// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { fetchSettings, updateSettings } from "../../lib/api";
import { resetSettingsStore } from "../../lib/settingsStore";
import { SettingsView } from "../SettingsView";

const field = (name: string, widget: object) => ({
  section: "web",
  field: name,
  label: name,
  category: "Web",
  description: "",
  advanced: false,
  profile_overridable: false,
  web_tab: "security",
  widget,
  validation: { rule: "none" },
  web_write: { policy: "requires_elevation", reason: "" },
});

vi.mock("../../lib/api", async (original) => ({
  ...(await original<object>()),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() =>
    Promise.resolve([field("server_name", { kind: "text" }), field("servers", { kind: "custom", id: "servers" })]),
  ),
  updateSettings: vi.fn(() => Promise.resolve("rejected" as const)),
}));

beforeEach(() => {
  resetSettingsStore();
  vi.mocked(fetchSettings).mockResolvedValue({
    web: { server_name: "Studio", servers: ["Work=https://work.example.com"] },
  });
});

const show = (jump?: string) =>
  render(
    <SettingsView
      onClose={() => {}}
      tab="security"
      onSelectTab={() => {}}
      onServerAboutRefresh={() => {}}
      field={jump}
    />,
  );

it("says so when a server is not removed because the list can't be read", async () => {
  show();
  const remove = await screen.findByRole("button", { name: "Remove Work" });
  vi.mocked(fetchSettings).mockResolvedValue(null);
  fireEvent.click(remove);
  expect((await screen.findByTestId("settings-header-save-error")).textContent).toContain("Failed to save");
  expect(updateSettings).not.toHaveBeenCalled();
});

it("says so when the Daemon refuses to remove this server's name", async () => {
  show();
  fireEvent.click(await screen.findByRole("button", { name: "Remove Studio" }));
  expect((await screen.findByTestId("settings-header-save-error")).textContent).toContain("Failed to save");
});

it("frees the form of a name whose save is never answered, and calls it unconfirmed until one is saved", async () => {
  const limit = new AbortController();
  vi.mocked(fetchSettings).mockResolvedValue({ web: { server_name: "", servers: [] } });
  vi.mocked(updateSettings)
    .mockClear()
    .mockImplementationOnce(
      (_patch, _profile, signal) =>
        new Promise((resolve) => signal?.addEventListener("abort", () => resolve("uncertain"))),
    );
  show();
  fireEvent.click(await screen.findByRole("button", { name: "Name this server" }));
  const form = within(screen.getByRole("dialog"));
  fireEvent.change(form.getByLabelText("Name"), { target: { value: "Studio" } });
  vi.spyOn(AbortSignal, "timeout").mockReturnValueOnce(limit.signal);
  const press = () => fireEvent.submit(form.getByLabelText("Name").closest("form")!);
  press();
  await waitFor(() => expect(updateSettings).toHaveBeenCalled());
  limit.abort();
  expect((await form.findByRole("alert")).textContent).toContain("Could not confirm the save");
  expect(form.getByRole<HTMLButtonElement>("button", { name: "Cancel" }).disabled).toBe(false);

  press();
  expect((await form.findByRole("alert")).textContent, "refused, but the first may have landed").toContain(
    "Could not confirm the save",
  );

  vi.mocked(fetchSettings).mockResolvedValue({ web: { server_name: "Studio", servers: [] } });
  vi.mocked(updateSettings).mockResolvedValueOnce("committed");
  press();
  await screen.findByRole("button", { name: "Remove Studio" });
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Add server" }));
  expect(vi.mocked(updateSettings).mock.calls.map(([patch]) => patch)).toEqual(
    Array(3).fill({ web: { server_name: "Studio" } }),
  );
});

it("a jump to this server's name goes to the servers row, which draws it", async () => {
  show("web.server_name");
  await waitFor(() =>
    expect(document.querySelector('[data-settings-field="web.servers"]')?.className).toContain("highlight"),
  );
});
