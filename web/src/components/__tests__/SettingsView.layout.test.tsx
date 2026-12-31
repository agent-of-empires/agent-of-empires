// @vitest-environment jsdom
// Settings layout: "Needs restart" said once on a section's heading, and still in each row's description.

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

let schema: unknown[] = [];
vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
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
/** The ids describing the control `label` names. */
const describedBy = (label: string) =>
  document
    .getElementById(screen.getByText(label).closest("label")!.htmlFor)
    ?.getAttribute("aria-describedby")
    ?.split(" ");

describe("Settings layout", () => {
  it("puts one Needs restart on a section's heading when its open rows need it, and keeps it on folded rows", async () => {
    schema = SYSTEMD;
    renderTab("idle-and-sleep");
    await screen.findByText("Run Sessions in systemd scopes");
    const heading = screen.getByRole("heading", { level: 3, name: /Keep Sessions running/ });
    expect(within(heading).getByText("Needs restart")).toBeTruthy();
    const group = screen.getByTestId("settings-keep-sessions-running");
    expect(within(group).getAllByText("Needs restart")).toHaveLength(1);
    expect(within(rowOf("Run Sessions in systemd scopes")).queryByText("Needs restart")).toBeNull();
    expect(describedBy("Run Sessions in systemd scopes")).toContain(within(heading).getByText("Needs restart").id);
    fireEvent.click(screen.getByRole("button", { name: /^Show \d+ more settings?/ }));
    expect(within(rowOf("Slice")).getByText("Needs restart")).toBeTruthy();
  });
});
