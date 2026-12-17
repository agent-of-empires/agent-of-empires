// @vitest-environment jsdom
// Settings layout: section headings, and "Needs restart" said once per section or beside a one-section page's title.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { resetSettingsStore } from "../../lib/settingsStore";

const row = (section: string, field: string, label: string, extra = {}) => ({
  section,
  field,
  label,
  widget: { kind: "toggle" },
  category: section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable: false,
  validation: { rule: "none" },
  advanced: false,
  ...extra,
});
const restart = { restart: true };

// The real flags: both open systemd rows and the folded ones need a restart.
const SYSTEMD = [
  row("systemd", "enabled", "Run Sessions in systemd scopes", restart),
  row("systemd", "survive_daemon_restart", "Keep Sessions running when the Daemon restarts", restart),
  row("systemd", "slice", "Slice", { ...restart, advanced: true, widget: { kind: "text" } }),
];
const TMUX_SOCKET = row("tmux", "socket_name", "Socket name", { ...restart, widget: { kind: "text" } });
const TMUX_MOUSE = row("tmux", "mouse", "Mouse");

// Notifications' Server defaults: the push rows need a restart, the plugin row applies at once.
const NOTIFY = [
  row("web", "notify_on_waiting", "A Session needs you", restart),
  row("web", "notify_on_error", "A Session hits an error", restart),
  row("web", "notify_muted_plugins", "Notifications from plugins"),
];

let schema: unknown[] = [];
// Browser push needs a service worker; this file only checks the schema sections under it.
vi.mock("../NotificationSettings", () => ({ NotificationSettings: () => null }));
vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() => Promise.resolve(schema)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  fetchAgents: vi.fn(() => Promise.resolve([])),
  fetchAcpOptionCatalog: vi.fn(() => Promise.resolve({ version: 1, agents: {} })),
}));

beforeEach(() => {
  resetSettingsStore();
  vi.clearAllMocks();
  vi.mocked(api.fetchSettings).mockResolvedValue({ systemd: {}, tmux: {}, session: {} } as never);
});

const renderTab = (tab: string) =>
  render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={() => {}}
      daemonPlatform="linux"
    />,
  );

/** The setting row holding `label`, found by its key's wrapper. */
const rowOf = (label: string) => screen.getByText(label).closest("[data-settings-field]") as HTMLElement;

describe("Settings layout", () => {
  it("puts one Needs restart on a section's heading when every open row needs it, and keeps it on folded rows", async () => {
    schema = SYSTEMD;
    renderTab("idle-and-sleep");
    await screen.findByText("Run Sessions in systemd scopes");
    const heading = screen.getByRole("heading", { level: 3, name: /Keep Sessions running/ });
    expect(within(heading).getByText("Needs restart")).toBeTruthy();
    const group = screen.getByTestId("settings-keep-sessions-running");
    expect(within(group).getAllByText("Needs restart")).toHaveLength(1);
    expect(within(rowOf("Run Sessions in systemd scopes")).queryByText("Needs restart")).toBeNull();
    fireEvent.click(within(group).getByRole("button", { name: /Advanced/ }));
    expect(within(rowOf("Slice")).getByText("Needs restart")).toBeTruthy();
    expect(screen.queryByTestId("settings-page-restart")).toBeNull();
  });

  it("leaves Needs restart on the rows of a section where only some need it", async () => {
    schema = [SYSTEMD[0], { ...SYSTEMD[1], restart: false }];
    renderTab("idle-and-sleep");
    await screen.findByText("Run Sessions in systemd scopes");
    expect(
      within(screen.getByRole("heading", { level: 3, name: /Keep Sessions running/ })).queryByText("Needs restart"),
    ).toBeNull();
    expect(within(rowOf("Run Sessions in systemd scopes")).getByText("Needs restart")).toBeTruthy();
  });

  it("says Needs restart once on Server defaults and Applies now on the plugin row", async () => {
    schema = NOTIFY;
    renderTab("notifications");
    await screen.findByText("A Session needs you");
    const heading = screen.getByRole("heading", { level: 3, name: /Server defaults/ });
    expect(within(heading).getByText("Needs restart")).toBeTruthy();
    expect(screen.getAllByText("Needs restart")).toHaveLength(1);
    expect(within(rowOf("A Session needs you")).queryByText("Needs restart")).toBeNull();
    expect(within(rowOf("Notifications from plugins")).getByText("Applies now")).toBeTruthy();
    expect(screen.getAllByText("Applies now")).toHaveLength(1);
  });

  it.each([
    ["every row needs a restart", [TMUX_SOCKET], true],
    ["one row doesn't", [TMUX_SOCKET, TMUX_MOUSE], false],
  ])(
    "on a page of one untitled section where %s, says Needs restart beside the title: %s",
    async (_, rows, onTitle) => {
      schema = rows;
      renderTab("tmux");
      await screen.findByText("Socket name");
      expect(!!screen.queryByTestId("settings-page-restart")).toBe(onTitle);
      expect(!!within(rowOf("Socket name")).queryByText("Needs restart")).toBe(!onTitle);
      expect(screen.getAllByText("Needs restart")).toHaveLength(1);
    },
  );
});
