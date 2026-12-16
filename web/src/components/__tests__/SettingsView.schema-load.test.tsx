// @vitest-environment jsdom

import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";

const PROFILES = [{ name: "main", is_default: true }];

const WORKTREE_SCHEMA = [
  {
    section: "worktree",
    field: "path_template",
    category: "Worktree",
    label: "Path Template",
    description: "",
    widget: { kind: "text" },
    web_write: { policy: "requires_elevation", reason: "host filesystem" },
    profile_overridable: true,
    validation: { rule: "none" },
    advanced: false,
  },
];

vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchAgents: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionPresets: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionMappings: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ worktree: {} })),
  // First load fails (returns null), retry succeeds. Closure reads
  // WORKTREE_SCHEMA lazily (the mock factory is hoisted above the const).
  getSettingsSchema: (() => {
    let calls = 0;
    return vi.fn(() => Promise.resolve(calls++ === 0 ? null : WORKTREE_SCHEMA));
  })(),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  createProfile: vi.fn(() => Promise.resolve(true)),
  renameProfile: vi.fn(() => Promise.resolve(true)),
  deleteProfile: vi.fn(() => Promise.resolve(true)),
  fetchMachineSettings: vi.fn(() => Promise.resolve(null)),
  getProfileSettings: vi.fn(() => Promise.resolve({ description: "", hooks: {} })),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  fetchMcpToggles: vi.fn(() => Promise.resolve(null)),
  setMcpToggle: vi.fn(() => Promise.resolve(true)),
}));

function renderView(tab: string, field?: string) {
  return render(
    <SettingsView onClose={() => {}} tab={tab} onSelectTab={vi.fn()} onServerAboutRefresh={() => {}} field={field} />,
  );
}

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(resetSettingsStore);

describe("SettingsView schema load", () => {
  it("shows an error + retry when the schema fails, then recovers", async () => {
    Element.prototype.scrollIntoView = vi.fn();
    renderView("worktrees", "worktree.path_template");

    // First fetch returned null -> error surfaced, not a blank tab.
    await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
    const retry = screen.getByRole("button", { name: "Retry" });

    // Retry refetches; the second call returns the schema and fields render.
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByText("Path Template")).toBeTruthy());
    expect(screen.queryByText("Failed to load settings schema.")).toBeNull();
    expect(vi.mocked(api.getSettingsSchema)).toHaveBeenCalledTimes(2);
    // A ?field= deep link waits for the successful load, so Retry completes it.
    expect(document.querySelector(".animate-settings-highlight")?.getAttribute("data-settings-field")).toBe(
      "worktree.path_template",
    );
  });

  it("keeps a mixed tab's non-schema rows visible when the schema fails", async () => {
    // The session tab mixes a non-schema row (the default-profile selector) with a SchemaSection.
    vi.mocked(api.getSettingsSchema).mockResolvedValue(null);
    renderView("defaults");

    await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
    // The non-schema selector is still there alongside the schema-slot error.
    expect(screen.getByText("Default profile")).toBeTruthy();
  });

  it("shows the failure and Retry in Profiles' configuration area, and Retry brings its links", async () => {
    vi.mocked(api.getSettingsSchema)
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(WORKTREE_SCHEMA as never);
    render(
      <MemoryRouter initialEntries={["/settings/profiles"]}>
        <SettingsView onClose={() => {}} tab="profiles" onSelectTab={vi.fn()} onServerAboutRefresh={() => {}} />
      </MemoryRouter>,
    );
    await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
    expect(screen.getByRole("heading", { name: "Edit configuration" })).toBeTruthy();
    const area = screen.getByText("Failed to load settings schema.").parentElement!;
    fireEvent.click(within(area).getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "Worktrees \u2192" })).toBeTruthy());
    expect(screen.queryByText("Failed to load settings schema.")).toBeNull();
  });

  it.each(["trash", "notifications"])("shows one schema error and one Retry on %s", async (tab) => {
    vi.mocked(api.getSettingsSchema).mockResolvedValue(null);
    renderView(tab);
    await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
    expect(screen.getAllByText("Failed to load settings schema.")).toHaveLength(1);
    expect(screen.getAllByRole("button", { name: "Retry" })).toHaveLength(1);
  });

  describe("Suggestions tab", () => {
    const SNAPSHOT = {
      prefs: {
        homepage: true,
        sidebar: false,
        refresh_minutes: 15,
        show_source_ref: true,
        provider_order: ["gh"],
      },
      providers: [{ id: "gh", name: "GitHub", status: "ok", enabled: true, sources: [] }],
      items: [],
    };
    beforeEach(() => {
      vi.mocked(api.fetchSuggestions).mockResolvedValue(SNAPSHOT as never);
    });

    it("renders when general settings fail to load", async () => {
      vi.mocked(api.fetchSettings).mockResolvedValue(null);
      renderView("suggestions");
      expect(await screen.findByText("Show in the sidebar")).toBeTruthy();
      expect(screen.queryByText("Loading settings...")).toBeNull();
    });

    it("shows the schema failure and Retry beside the provider source settings", async () => {
      vi.mocked(api.fetchSettings).mockResolvedValue({ worktree: {} });
      vi.mocked(api.getSettingsSchema).mockResolvedValue(null);
      renderView("suggestions");
      expect(await screen.findByText("Show in the sidebar")).toBeTruthy();
      await waitFor(() => expect(screen.getByText("Failed to load settings schema.")).toBeTruthy());
      expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
    });
  });
});
