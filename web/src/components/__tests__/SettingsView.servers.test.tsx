// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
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

it("a jump to this server's name goes to the servers row, which draws it", async () => {
  show("web.server_name");
  await waitFor(() =>
    expect(document.querySelector('[data-settings-field="web.servers"]')?.className).toContain("highlight"),
  );
});
