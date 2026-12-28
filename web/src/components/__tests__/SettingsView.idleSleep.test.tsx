// @vitest-environment jsdom
// Settings › Sessions › Idle & sleep: each row saves to its own section.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { resetSettingsStore } from "../../lib/settingsStore";

const PROFILES = [{ name: "main", is_default: true }];

const row = (section: string, field: string, label: string, widget: Record<string, unknown>, extra = {}) => ({
  section,
  field,
  label,
  widget,
  category: section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable: true,
  validation: { rule: "none" },
  advanced: false,
  ...extra,
});
const here = { web_tab: "idle-and-sleep" };
const global = { profile_overridable: false };
const number = { kind: "number", min: 0 };

// The real shapes, as GET /api/settings/schema serves them.
const SCHEMA = [
  row("session", "auto_stop_idle_secs", "Stop Idle Terminal view Sessions after", number, here),
  row("session", "prevent_sleep_when_active", "Keep the computer awake", { kind: "toggle" }, { ...here, ...global }),
  row("session", "prevent_sleep_idle_grace_minutes", "Let the computer sleep after", number, {
    ...here,
    ...global,
    advanced: true,
  }),
  row("acp", "auto_stop_idle_secs", "Stop Idle Structured view Sessions after", number, here),
  row("systemd", "enabled", "Run Sessions in systemd scopes", { kind: "toggle" }, global),
  row(
    "systemd",
    "survive_daemon_restart",
    "Keep Sessions running when the Daemon restarts",
    { kind: "toggle" },
    global,
  ),
  row("systemd", "slice", "Slice", { kind: "text" }, { ...global, advanced: true }),
  row(
    "systemd",
    "memory_max",
    "Memory limit per Session",
    { kind: "optional_text" },
    { ...global, advanced: true, validation: { rule: "memory_limit" } },
  ),
  row("systemd", "tasks_max", "Limit processes per Session", number, { ...global, advanced: true }),
];

vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  fetchAgents: vi.fn(() => Promise.resolve([])),
  fetchAcpOptionCatalog: vi.fn(() => Promise.resolve({ version: 1, agents: {} })),
}));

beforeEach(() => {
  resetSettingsStore();
  vi.clearAllMocks();
  vi.mocked(api.fetchSettings).mockResolvedValue({
    session: { auto_stop_idle_secs: 0, prevent_sleep_when_active: false },
    acp: { auto_stop_idle_secs: 3600 },
    systemd: { enabled: true, survive_daemon_restart: true, slice: "aoe.slice" },
  } as never);
});

function renderTab(tab: string, daemonPlatform: string) {
  const onServerAboutRefresh = vi.fn();
  render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={onServerAboutRefresh}
      daemonPlatform={daemonPlatform}
    />,
  );
  return { onServerAboutRefresh };
}

const spin = (label: string) => screen.getByRole("spinbutton", { name: label }) as HTMLInputElement;

function commit(input: HTMLInputElement, value: string) {
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value } });
  fireEvent.blur(input);
}

describe("Idle & sleep", () => {
  it("saves each idle and sleep row to its own section, and the Structured view one refreshes what the composer reads", async () => {
    const { onServerAboutRefresh } = renderTab("idle-and-sleep", "macos");
    await screen.findByText("Stop Idle Terminal view Sessions after");
    commit(spin("Stop Idle Terminal view Sessions after"), "1800");
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ session: { auto_stop_idle_secs: 1800 } }, "main"),
    );
    commit(spin("Stop Idle Structured view Sessions after"), "7200");
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ acp: { auto_stop_idle_secs: 7200 } }, "main"),
    );
    await waitFor(() => expect(onServerAboutRefresh).toHaveBeenCalled());
    fireEvent.click(screen.getByRole("switch", { name: "Keep the computer awake" }));
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
        { session: { prevent_sleep_when_active: true } },
        "main",
      ),
    );
    // Off Linux, Sleep has the page's only advanced row.
    fireEvent.click(screen.getByRole("button", { name: /^Show \d+ more settings?/ }));
    commit(spin("Let the computer sleep after"), "15");
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith(
        { session: { prevent_sleep_idle_grace_minutes: 15 } },
        "main",
      ),
    );
  });

  it("saves each Keep Sessions running row, the slice and limits included, to systemd for a Linux Daemon", async () => {
    renderTab("idle-and-sleep", "linux");
    const section = await screen.findByTestId("settings-keep-sessions-running");
    fireEvent.click(within(section).getByRole("switch", { name: "Run Sessions in systemd scopes" }));
    await waitFor(() =>
      expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ systemd: { enabled: false } }, "main"),
    );
    fireEvent.click(screen.getByRole("button", { name: /^Show \d+ more settings?/ }));
    const folded = screen.getByTestId("settings-fold-advanced");
    const text = (name: string) => within(folded).getByRole("textbox", { name }) as HTMLInputElement;
    for (const [input, value, patch] of [
      [() => text("Slice"), "aoe-{profile}.slice", { slice: "aoe-{profile}.slice" }],
      [() => text("Memory limit per Session"), "4G", { memory_max: "4G" }],
      [
        () => within(folded).getByRole("spinbutton", { name: "Limit processes per Session" }) as HTMLInputElement,
        "512",
        { tasks_max: 512 },
      ],
    ] as const) {
      commit(input(), value);
      await waitFor(() => expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ systemd: patch }, "main"));
    }
  });
});
