// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi, beforeEach } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { NavigationType } from "react-router-dom";
import { SettingsView } from "../SettingsView";
import {
  fetchDevices,
  fetchPlugins,
  fetchSettings,
  fetchSpeech,
  fetchThemes,
  type DeviceSession,
  type PluginView,
  type ThemeChoice,
} from "../../lib/api";

const { SETTINGS } = vi.hoisted(() => ({
  SETTINGS: { sandbox: {}, updates: {}, acp: {}, session: {}, systemd: {}, logging: {}, theme: { name: "zinc" } },
}));

const SCHEMA = [
  ["sandbox", "enabled_by_default", true],
  ["updates", "check_mode", false],
  ["session", "delete_to_trash", true],
  ["session", "smart_rename", true],
  ["systemd", "enabled", false],
  ["logging", "level", false],
].map(([section, field, profile_overridable]) => ({
  section,
  field,
  label: String(field),
  widget: { kind: "toggle" },
  advanced: false,
  category: section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable,
  validation: { rule: "none" },
}));

vi.mock("../../lib/api", () => ({
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchDockerStatus: vi.fn(() => Promise.resolve({ available: false, runtime: null, runtime_name: null })),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchAgents: vi.fn(() => Promise.resolve(null)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionPresets: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionMappings: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  getSandboxLoginStatus: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve(SETTINGS)),
  fetchThemes: vi.fn(() => Promise.resolve([{ name: "zinc", label: "Zinc" }])),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  fetchPasskeys: vi.fn(() => Promise.resolve([])),
  passkeysSupported: vi.fn(() => true),
  registerPasskey: vi.fn(),
  removePasskey: vi.fn(),
  fetchDevices: vi.fn(() => Promise.resolve([])),
  revokeDevice: vi.fn(),
  signOutAllDevices: vi.fn(),
}));

vi.mock("../settings/LogsSettings", () => ({ LogsSettings: () => <div data-testid="logs-viewer" /> }));

afterEach(() => {
  cleanup();
  localStorage.clear();
});

function renderView(tab: string | null, field?: string, mode: { readOnly?: boolean; cityhall?: boolean } = {}) {
  const onSelectTab = vi.fn();
  render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={onSelectTab}
      onServerAboutRefresh={() => {}}
      field={field}
      readOnly={mode.readOnly}
      cityhall={mode.cityhall}
    />,
  );
  return { onSelectTab };
}

import { resetSettingsStore } from "../../lib/settingsStore";

const heading = () => screen.getByRole("heading", { level: 2 }).textContent;

beforeEach(resetSettingsStore);

describe("SettingsView navigation", () => {
  it("without a tab lists grouped sections, remembering the pick for the next open", () => {
    const { onSelectTab } = renderView(null);
    const list = screen.getByTestId("settings-section-list");
    expect(within(list).getByText("Appearance")).toBeTruthy();
    fireEvent.click(within(list).getByRole("button", { name: /Notifications/ }));
    expect(onSelectTab).toHaveBeenCalledWith("notifications");

    cleanup();
    renderView(null);
    expect(heading()).toBe("Notifications");
  });

  it("starts with the phone app's own settings, only in an app that opens them", async () => {
    const agent = vi
      .spyOn(navigator, "userAgent", "get")
      .mockReturnValue("Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1");
    const openSettings = vi.fn();
    const older = { serverName: "Studio", openServers: vi.fn(), hasSwitcher: vi.fn() };
    window.aoeApp = { ...older, openSettings };
    renderView(null, undefined, { readOnly: true, cityhall: true });
    const list = screen.getByTestId("settings-section-list");
    expect(within(list).getAllByRole("button")[0]!.textContent).toMatch(/^This app/);
    expect(within(list).getByText("Studio")).toBeTruthy();
    fireEvent.click(within(list).getByRole("button", { name: /^This app/ }));
    const search = await screen.findByPlaceholderText("Search settings...");
    fireEvent.change(search, { target: { value: "theme" } });
    fireEvent.click(await screen.findByTestId("settings-search-hit-page-app"));
    expect(openSettings).toHaveBeenCalledTimes(2);

    cleanup();
    window.aoeApp = older;
    renderView(null);
    expect(screen.queryByText("This app")).toBeNull();
    expect(screen.queryByText("Studio")).toBeNull();
    delete window.aoeApp;
    agent.mockRestore();
  });

  it("clears phone-list labels while reloading and after a failed visit, then shows fresh values", async () => {
    localStorage.setItem("aoe-settings-last-tab", "layout");
    const device = {
      session_id: "device",
      user_agent: "Browser",
      created_ip: "127.0.0.1",
      created_at: "",
      last_seen: "",
      current: true,
    } satisfies DeviceSession;
    const pendingDevices = Promise.withResolvers<DeviceSession[] | null>();
    const pendingThemes = Promise.withResolvers<ThemeChoice[]>();
    const staleDevices = Promise.withResolvers<DeviceSession[] | null>();
    const staleThemes = Promise.withResolvers<ThemeChoice[]>();
    vi.mocked(fetchDevices)
      .mockClear()
      .mockResolvedValueOnce([device])
      .mockReturnValueOnce(pendingDevices.promise)
      .mockReturnValueOnce(staleDevices.promise)
      .mockResolvedValueOnce([]);
    vi.mocked(fetchThemes)
      .mockClear()
      .mockResolvedValueOnce([{ name: "zinc", label: "Zinc" }])
      .mockReturnValueOnce(pendingThemes.promise)
      .mockReturnValueOnce(staleThemes.promise)
      .mockResolvedValueOnce([{ name: "zinc", label: "Fresh theme" }]);
    const view = (tab: string | null) => (
      <SettingsView onClose={() => {}} tab={tab} onSelectTab={() => {}} onServerAboutRefresh={() => {}} />
    );
    const row = (label: RegExp) =>
      within(screen.getByTestId("settings-section-list")).getByRole("button", { name: label });
    const devices = () => row(/^Devices & passkeys/);
    const theme = () => row(/^Theme/);
    const { rerender } = render(view(null));
    await within(devices()).findByText("1");
    await within(theme()).findByText("Zinc");

    rerender(view("layout"));
    expect(screen.queryByTestId("settings-section-list")).toBeNull();
    rerender(view(null));
    expect(fetchDevices).toHaveBeenCalledTimes(2);
    expect(fetchThemes).toHaveBeenCalledTimes(2);
    expect(devices().textContent).toBe("Devices & passkeys");
    expect(theme().textContent).toBe("Theme");
    await act(async () => {
      pendingDevices.resolve(null);
      pendingThemes.resolve([]);
    });
    expect(devices().textContent).toBe("Devices & passkeys");
    expect(theme().textContent).toBe("Theme");

    rerender(view("layout"));
    rerender(view(null));
    expect(fetchDevices).toHaveBeenCalledTimes(3);
    expect(fetchThemes).toHaveBeenCalledTimes(3);
    rerender(view("layout"));
    rerender(view(null));
    await within(devices()).findByText("0");
    await within(theme()).findByText("Fresh theme");
    await act(async () => {
      staleDevices.resolve([device]);
      staleThemes.resolve([{ name: "zinc", label: "Stale theme" }]);
    });
    expect(within(devices()).getByText("0")).toBeTruthy();
    expect(within(theme()).getByText("Fresh theme")).toBeTruthy();
  });

  it.each([
    ["layout", "tree file", "diff-tree"],
    ["devices", "sign out", "connected-devices"],
  ])("a hand-written row hit opens %s and scrolls to and highlights the row", async (tab, query, id) => {
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const { onSelectTab } = renderView(tab);
    // The box is disabled until the schema loads.
    fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: query } });
    fireEvent.click(await screen.findByTestId(`settings-search-hit-row-${id}`));
    expect(onSelectTab).toHaveBeenCalledWith(tab);
    const row = await waitFor(() => {
      const el = document.querySelector(`[data-settings-anchor="${id}"]`);
      expect(el).not.toBeNull();
      return el!;
    });
    await waitFor(() => expect(scroll.mock.contexts).toContain(row));
    expect(row.classList.contains("animate-settings-highlight")).toBe(true);
    scroll.mockRestore();
  });

  it("says at Speech how many suggested words wait, and finds their switch", async () => {
    const suggestions = { on: true, waiting: 3, phrases: [] };
    vi.mocked(fetchSpeech).mockResolvedValueOnce({
      connection: null,
      local_server: null,
      cloud_providers: [],
      suggestions,
    });
    renderView("theme");
    expect(await screen.findByRole("button", { name: /^Speech, suggested words: ?3$/ })).toBeTruthy();
    const find = async () =>
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "fix twice" } });
    await find();
    expect(await screen.findByTestId("settings-search-hit-row-suggest-words")).toBeTruthy();

    // Without an own server there is no such switch.
    cleanup();
    renderView("theme");
    await find();
    expect(screen.queryByTestId("settings-search-hit-row-suggest-words")).toBeNull();
  });

  it("reads the installed plugins again on return to their page, and not for another page", async () => {
    const plugin: PluginView = {
      id: "acme.kit",
      name: "Acme Kit",
      version: "1.0.0",
      description: "",
      icon: null,
      icon_asset_url: null,
      enabled: true,
      builtin: false,
      validation: "local",
      source: null,
      capabilities: [],
      ui_contributions: [],
      granted: true,
      needs_reapproval: false,
      revision: null,
    };
    vi.mocked(fetchPlugins).mockClear();
    vi.mocked(fetchPlugins).mockResolvedValueOnce({
      plugins: [plugin],
      load_errors: [],
    });
    const view = (tab: string) => (
      <SettingsView onClose={() => {}} tab={tab} onSelectTab={() => {}} onServerAboutRefresh={() => {}} />
    );
    const { rerender } = render(view("plugins"));
    await screen.findByText("Acme Kit");
    expect(fetchPlugins).toHaveBeenCalledTimes(1);

    vi.mocked(fetchPlugins).mockResolvedValueOnce({ plugins: [], load_errors: [] });
    rerender(view("layout"));
    await act(() => new Promise((resolve) => setTimeout(resolve)));
    expect(fetchPlugins).toHaveBeenCalledTimes(1);
    rerender(view("plugins"));
    await waitFor(() => expect(screen.queryByText("Acme Kit")).toBeNull());
    expect(fetchPlugins).toHaveBeenCalledTimes(2);
  });

  // #6408: a reveal waiting on its row belongs to the jump's entry; Back to an earlier one drops it.
  it("Back to an earlier entry of the same page drops a row hit whose row is still loading", async () => {
    const settings = Promise.withResolvers<typeof SETTINGS>();
    vi.mocked(fetchSettings).mockReturnValueOnce(settings.promise as never);
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const view = (historyKey: string, navigationType: NavigationType) => (
      <SettingsView
        onClose={() => {}}
        tab="layout"
        onSelectTab={() => {}}
        onServerAboutRefresh={() => {}}
        historyKey={historyKey}
        navigationType={navigationType}
      />
    );
    const { rerender } = render(view("first", NavigationType.Push));
    await screen.findByText("Loading settings...");
    fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "side-by-side" } });
    fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-split"));
    // The jump opens its own Layout entry, then Back returns to the first one.
    rerender(view("jump", NavigationType.Push));
    rerender(view("first", NavigationType.Pop));
    await act(async () => settings.resolve(SETTINGS));
    const row = await waitFor(() => document.querySelector('[data-settings-anchor="diff-split"]')!);
    await act(() => new Promise((r) => requestAnimationFrame(r)));
    expect(row.classList.contains("animate-settings-highlight")).toBe(false);
    expect(scroll.mock.contexts).not.toContain(row);
    scroll.mockRestore();
  });

  describe("the settings shell", () => {
    it.each([
      [false, true],
      [true, false],
    ])("read-only %s keeps Logs and its log level, showing the viewer: %s", async (readOnly, viewer) => {
      renderView("logs", undefined, { readOnly });
      await screen.findByText("level");
      expect(heading()).toBe("Logs");
      expect(screen.getByRole("switch", { name: "Terminal debug overlay" })).toBeTruthy();
      expect(!!screen.queryByTestId("logs-viewer")).toBe(viewer);
    });

    it("gives CityHall its short nav", () => {
      renderView("theme", undefined, { cityhall: true });
      const nav = screen.getByRole("button", { name: "Theme" }).closest("nav")!;
      expect(
        within(nav)
          .getAllByRole("button")
          .map((b) => b.textContent),
      ).toEqual(["Theme", "Trash", "MCP servers", "Usage data", "Plugins"]);
    });
  });

  it.each([
    ["sandbox", "enabled_by_default", true],
    ["updates", "check_mode", false],
  ])("on %s, shows the profile picker only for profile-overridable fields", async (tab, field, shown) => {
    renderView(tab);
    // The field renders from the same schema, so the picker has had its chance.
    await screen.findByText(field);
    expect(!!screen.queryByTestId("settings-profile-picker")).toBe(shown);
  });
});
