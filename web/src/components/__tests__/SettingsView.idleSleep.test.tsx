// @vitest-environment jsdom
// Settings › Sessions › Idle & sleep: the idle-stop pair and Sleep on every platform, Keep Sessions running on Linux.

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
  row("session", "smart_rename", "Smart Session Rename", { kind: "toggle" }),
  row("acp", "auto_stop_idle_secs", "Stop Idle Structured view Sessions after", number, here),
  row("acp", "max_concurrent_workers", "Structured view Sessions at once", number),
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
const MOVED = [
  "Stop Idle Terminal view Sessions after",
  "Stop Idle Structured view Sessions after",
  "Keep the computer awake",
  "Let the computer sleep after",
];
const LINUX_ROWS = ["Run Sessions in systemd scopes", "Keep Sessions running when the Daemon restarts"];

vi.mock("../../lib/api", () => ({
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
    session: { auto_stop_idle_secs: 0, prevent_sleep_when_active: false, smart_rename: true },
    acp: { auto_stop_idle_secs: 3600 },
    systemd: { enabled: true, survive_daemon_restart: true, slice: "aoe.slice" },
  } as never);
});

function renderTab(tab: string, daemonPlatform?: string) {
  const onServerAboutRefresh = vi.fn();
  const view = (platform?: string) => (
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={onServerAboutRefresh}
      daemonPlatform={platform}
    />
  );
  const utils = render(view(daemonPlatform));
  return { ...utils, onServerAboutRefresh, rerenderOn: (platform?: string) => utils.rerender(view(platform)) };
}

const labelsInOrder = (labels: string[]) =>
  labels.map((l) => screen.getByText(l)).every((el, i, all) => i === 0 || all[i - 1]!.compareDocumentPosition(el) & 4);
const spin = (label: string) => screen.getByRole("spinbutton", { name: label }) as HTMLInputElement;

function commit(input: HTMLInputElement, value: string) {
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value } });
  fireEvent.blur(input);
}

describe("Idle & sleep", () => {
  it("shows the idle pair, then Sleep, then Keep Sessions running for a Linux Daemon, with the Profile picker", async () => {
    renderTab("idle-and-sleep", "linux");
    await screen.findByText("Run Sessions in systemd scopes");
    expect(
      labelsInOrder(["Idle", "Stop Idle Terminal view Sessions after", "Stop Idle Structured view Sessions after"]),
    ).toBe(true);
    expect(labelsInOrder(["Stop Idle Structured view Sessions after", "Sleep", "Keep the computer awake"])).toBe(true);
    expect(labelsInOrder(["Keep the computer awake", "Keep Sessions running", ...LINUX_ROWS])).toBe(true);
    // Each group folds its own advanced rows.
    const folds = screen.getAllByRole("button", { name: /Advanced/ });
    expect(folds).toHaveLength(2);
    expect(screen.queryByText("Let the computer sleep after")).toBeNull();
    fireEvent.click(folds[0]!);
    expect(screen.getByText("Let the computer sleep after")).toBeTruthy();
    fireEvent.click(folds[1]!);
    expect(screen.getByText("Slice")).toBeTruthy();
    expect(screen.getByTestId("settings-profile-picker")).toBeTruthy();
  });

  it.each([["macos"], [undefined]])(
    "for a Daemon on %s, hides only Keep Sessions running and keeps the idle and sleep rows",
    async (platform) => {
      renderTab("idle-and-sleep", platform);
      await screen.findByText("Keep the computer awake");
      for (const label of MOVED.slice(0, 3)) expect(screen.getByText(label)).toBeTruthy();
      expect(screen.queryByTestId("settings-keep-sessions-running")).toBeNull();
      for (const label of LINUX_ROWS) expect(screen.queryByText(label)).toBeNull();
      expect(screen.getAllByRole("button", { name: /Advanced/ })).toHaveLength(1);
    },
  );

  it("adds Keep Sessions running once the platform turns out to be Linux, and never for macOS", async () => {
    const { rerenderOn } = renderTab("idle-and-sleep");
    await screen.findByText("Keep the computer awake");
    expect(screen.queryByTestId("settings-keep-sessions-running")).toBeNull();
    rerenderOn("macos");
    expect(screen.queryByTestId("settings-keep-sessions-running")).toBeNull();
    rerenderOn("linux");
    expect(within(screen.getByTestId("settings-keep-sessions-running")).getByText(LINUX_ROWS[0]!)).toBeTruthy();
  });

  it.each([
    ["linux", 1],
    ["macos", 0],
    [undefined, 0],
  ])("for a Daemon on %s, search finds the sleep row and %s systemd rows", async (platform, systemdHits) => {
    renderTab("idle-and-sleep", platform);
    await screen.findByText("Keep the computer awake");
    const box = screen.getByPlaceholderText("Search settings...");
    // A hit that applies everywhere shows first, so the systemd count is read from a settled index.
    fireEvent.change(box, { target: { value: "awake" } });
    expect(await screen.findByTestId("settings-search-hit-session-prevent_sleep_when_active")).toBeTruthy();
    fireEvent.change(box, { target: { value: "systemd" } });
    await waitFor(() =>
      expect(screen.queryByTestId("settings-search-hit-session-prevent_sleep_when_active")).toBeNull(),
    );
    expect(screen.queryAllByTestId("settings-search-hit-systemd-enabled")).toHaveLength(systemdHits);
  });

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
    // Off Linux, Sleep's is the page's only Advanced fold.
    fireEvent.click(screen.getByRole("button", { name: /Advanced/ }));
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
    fireEvent.click(within(section).getByRole("button", { name: /Advanced/ }));
    const text = (name: string) => within(section).getByRole("textbox", { name }) as HTMLInputElement;
    for (const [input, value, patch] of [
      [() => text("Slice"), "aoe-{profile}.slice", { slice: "aoe-{profile}.slice" }],
      [() => text("Memory limit per Session"), "4G", { memory_max: "4G" }],
      [
        () => within(section).getByRole("spinbutton", { name: "Limit processes per Session" }) as HTMLInputElement,
        "512",
        { tasks_max: 512 },
      ],
    ] as const) {
      commit(input(), value);
      await waitFor(() => expect(vi.mocked(api.updateSettings)).toHaveBeenCalledWith({ systemd: patch }, "main"));
    }
  });

  it("leaves the moved rows off Defaults, which keeps its other Session and Structured view rows", async () => {
    renderTab("defaults", "linux");
    await screen.findByText("Smart Session Rename");
    expect(screen.getByText("Structured view Sessions at once")).toBeTruthy();
    // Defaults' Advanced folds would hold the two that were advanced there.
    for (const fold of screen.queryAllByRole("button", { name: /Advanced/ })) fireEvent.click(fold);
    for (const label of MOVED) expect(screen.queryByText(label)).toBeNull();
  });
});
