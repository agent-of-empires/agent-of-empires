// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsView } from "../../SettingsView";
import * as api from "../../../lib/api";
import { resetSettingsStore } from "../../../lib/settingsStore";
import { descriptor } from "./fixtures";

// `mcp.enabled` is a global-only toggle that lives on the MCP servers tab, not under Web.
const MCP_ENABLED = descriptor({
  section: "mcp",
  field: "enabled",
  category: "Mcp",
  label: "Let other apps control AoE",
  profile_overridable: false,
});

vi.mock("../../../lib/api", () => ({
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchMcpServers: vi.fn(() =>
    Promise.resolve({
      agent: "claude",
      effective: [],
      disabled: [],
      keptOnRemoval: [],
      conflicts: [],
      driftPaused: false,
    }),
  ),
  fetchMcpToggles: vi.fn(() => Promise.resolve({ rows: [], plugins: [] })),
  fetchMcpLogins: vi.fn(() => Promise.resolve([])),
  fetchSettings: vi.fn(() => Promise.resolve({ mcp: { enabled: false } })),
  getSettingsSchema: vi.fn(() => Promise.resolve([MCP_ENABLED])),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateTheme: vi.fn(() => Promise.resolve(true)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  createProfile: vi.fn(() => Promise.resolve(true)),
  renameProfile: vi.fn(() => Promise.resolve(true)),
  deleteProfile: vi.fn(() => Promise.resolve(true)),
}));

beforeEach(() => {
  resetSettingsStore();
  vi.clearAllMocks();
});

describe("mcp.enabled setting", () => {
  it("does not offer the switch before the stored value has loaded", async () => {
    vi.mocked(api.fetchSettings).mockReturnValueOnce(new Promise(() => {}));
    render(
      <SettingsView onClose={() => {}} tab="mcp-servers" onSelectTab={() => {}} onServerAboutRefresh={() => {}} />,
    );
    expect(await screen.findByText("Loading settings...")).toBeTruthy();
    expect(screen.queryByRole("switch", { name: "Let other apps control AoE" })).toBeNull();
  });

  it("shows on the MCP servers tab and saves { mcp: { enabled } }", async () => {
    render(
      <SettingsView onClose={() => {}} tab="mcp-servers" onSelectTab={() => {}} onServerAboutRefresh={() => {}} />,
    );
    const toggle = await screen.findByRole("switch", { name: "Let other apps control AoE" });
    expect(toggle.getAttribute("aria-checked")).toBe("false");

    fireEvent.click(toggle);
    await waitFor(() => expect(api.updateSettings).toHaveBeenCalledWith({ mcp: { enabled: true } }, "main"));
  });
});
