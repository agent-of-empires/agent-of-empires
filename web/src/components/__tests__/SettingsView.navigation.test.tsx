// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi, beforeEach } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";

const SCHEMA = [
  ["sandbox", "enabled_by_default", true],
  ["updates", "check_mode", false],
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
// The New Session wizard's "Change in Settings" link targets this advanced, elevation-gated field.
SCHEMA.push({
  section: "acp",
  field: "allowed_agents",
  label: "allowed_agents",
  widget: { kind: "list" },
  advanced: true,
  category: "acp",
  description: "",
  web_write: { policy: "requires_elevation", reason: "restricts which coding agents a session may run" },
  profile_overridable: false,
  validation: { rule: "str_list" },
} as (typeof SCHEMA)[number]);

vi.mock("../../lib/api", () => ({
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchAgents: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionPresets: vi.fn(() => Promise.resolve(null)),
  fetchSuggestionMappings: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  getSandboxLoginStatus: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ sandbox: {}, updates: {}, acp: {} })),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
}));

afterEach(() => {
  cleanup();
  localStorage.clear();
});

function renderView(tab: string | null, field?: string) {
  const onSelectTab = vi.fn();
  const onShowList = vi.fn();
  render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={onSelectTab}
      onShowList={onShowList}
      onServerAboutRefresh={() => {}}
      field={field}
    />,
  );
  return { onSelectTab, onShowList };
}

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(resetSettingsStore);

describe("SettingsView navigation", () => {
  it("keeps the Suggestions tab reachable when its snapshot fails to load", async () => {
    renderView("suggestions");
    expect(await screen.findByText("Could not load suggestions.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("without a tab lists grouped sections, remembering the pick for the next open", () => {
    const { onSelectTab } = renderView(null);
    const list = screen.getByTestId("settings-section-list");
    expect(within(list).getByText("Dashboard")).toBeTruthy();
    fireEvent.click(within(list).getByRole("button", { name: /Notifications/ }));
    expect(onSelectTab).toHaveBeenCalledWith("notifications");

    cleanup();
    renderView(null);
    expect(screen.getByRole("heading", { level: 2 }).textContent).toBe("Notifications");
  });

  it("a hand-written row hit opens its page and scrolls to and highlights the row", async () => {
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const { onSelectTab } = renderView("diff");
    // The box is disabled until the schema loads.
    fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "tree file" } });
    fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-tree"));
    expect(onSelectTab).toHaveBeenCalledWith("diff");
    const row = document.querySelector('[data-settings-anchor="diff-tree"]')!;
    await waitFor(() => expect(scroll.mock.contexts).toContain(row));
    expect(row.classList.contains("animate-settings-highlight")).toBe(true);
    scroll.mockRestore();
  });

  it("on a tab page, the header returns to the section list", () => {
    const { onShowList } = renderView("sandbox");
    expect(screen.queryByTestId("settings-section-list")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /All settings/ }));
    expect(onShowList).toHaveBeenCalled();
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

  describe("?field= deep link", () => {
    const highlighted = () => document.querySelector(".animate-settings-highlight");

    it.each([
      ["sandbox", "sandbox.enabled_by_default"],
      // Advanced: a closed fold renders no rows, so the highlight proves it opened.
      ["structured-view", "acp.allowed_agents"],
    ])("highlights and scrolls to the row on the open tab: %s", async (tab, field) => {
      const scrollIntoView = vi.fn();
      Element.prototype.scrollIntoView = scrollIntoView;
      renderView(tab, field);
      await waitFor(() => expect(scrollIntoView).toHaveBeenCalled());
      expect(highlighted()?.getAttribute("data-settings-field")).toBe(field);
    });

    it("refocuses when the same field returns after it was dropped (browser Back)", async () => {
      const scrollIntoView = vi.fn();
      Element.prototype.scrollIntoView = scrollIntoView;
      const view = (field?: string) => (
        <SettingsView
          onClose={() => {}}
          tab="sandbox"
          onSelectTab={() => {}}
          onServerAboutRefresh={() => {}}
          field={field}
        />
      );
      const { rerender } = render(view("sandbox.enabled_by_default"));
      await waitFor(() => expect(scrollIntoView).toHaveBeenCalledTimes(1));
      rerender(view(undefined));
      rerender(view("sandbox.enabled_by_default"));
      await waitFor(() => expect(scrollIntoView).toHaveBeenCalledTimes(2));
    });

    it.each([["sandbox.nope"], ["updates.check_mode"]])("opens the tab without error for %s", async (field) => {
      renderView("sandbox", field);
      await screen.findByText("enabled_by_default");
      expect(highlighted()).toBeNull();
    });
  });
});
