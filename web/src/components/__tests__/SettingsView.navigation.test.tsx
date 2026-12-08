// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi, beforeEach } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";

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
  fetchPasskeys: vi.fn(() => Promise.resolve([])),
  passkeysSupported: vi.fn(() => true),
  registerPasskey: vi.fn(),
  removePasskey: vi.fn(),
  fetchDevices: vi.fn(() => Promise.resolve([])),
  revokeDevice: vi.fn(),
  signOutAllDevices: vi.fn(),
}));

// Search offers the Passkeys row only where the browser can add one.
vi.mock("../../lib/passkeySupport", () => ({ passkeysSupported: () => true }));

afterEach(() => {
  cleanup();
  localStorage.clear();
});

function renderView(tab: string | null, field?: string, historyKey?: string) {
  const onSelectTab = vi.fn();
  const onShowList = vi.fn();
  let key = historyKey;
  const view = (t: string | null) => (
    <SettingsView
      onClose={() => {}}
      tab={t}
      onSelectTab={onSelectTab}
      onShowList={onShowList}
      onServerAboutRefresh={() => {}}
      field={field}
      historyKey={key}
    />
  );
  const { rerender } = render(view(tab));
  /** The route changing from outside, as browser Back does; `entry` is the history entry it lands on. */
  const showTab = (t: string | null, entry = key) => {
    key = entry;
    rerender(view(t));
  };
  return { onSelectTab, onShowList, showTab };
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

  describe("a row hit whose page is not open yet", () => {
    // Passkeys stays loading throughout: its section must already carry the anchor.
    beforeEach(() => {
      vi.mocked(api.fetchPasskeys).mockImplementation(() => new Promise(() => {}));
    });
    afterEach(() => {
      vi.mocked(api.fetchPasskeys).mockImplementation(() => Promise.resolve([]));
      vi.restoreAllMocks();
    });
    const search = async (query: string, hit: string) => {
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: query } });
      fireEvent.click(await screen.findByTestId(`settings-search-hit-${hit}`));
    };
    // Two frames: the observer reveals on insertion, and the scroll waits one frame.
    const frames = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));

    it("is revealed when its page arrives, on the loading section's heading", async () => {
      const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
      const { onSelectTab, showTab } = renderView("diff");
      await search("passkey", "row-passkeys");
      expect(onSelectTab).toHaveBeenCalledWith("devices");
      expect(document.querySelector('[data-settings-anchor="passkeys"]')).toBeNull();
      showTab("devices");
      const heading = await screen.findByRole("heading", { name: "Passkeys" });
      await waitFor(() => expect(scroll.mock.contexts).toContain(heading));
      expect(heading.classList.contains("animate-settings-highlight")).toBe(true);
    });

    it("waits under the phone's section list for its page to show, though its anchor is already mounted", async () => {
      // The list renders the last tab, hidden, under it: here Devices, with the Passkeys heading in it.
      localStorage.setItem("aoe-settings-last-tab", "devices");
      const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
      const { onSelectTab, showTab } = renderView(null);
      await search("passkey", "row-passkeys");
      expect(onSelectTab).toHaveBeenCalledWith("devices");
      const heading = document.querySelector('[data-settings-anchor="passkeys"]')!;
      expect(heading).not.toBeNull();
      await frames();
      expect(scroll.mock.contexts).not.toContain(heading);
      expect(heading.classList.contains("animate-settings-highlight")).toBe(false);
      // The jump's route arrives late.
      showTab("devices");
      await waitFor(() => expect(scroll.mock.contexts).toContain(heading));
      expect(heading.classList.contains("animate-settings-highlight")).toBe(true);
    });

    it.each([
      ["a newer search hit", () => search("devices", "page-devices")],
      ["another tab opening from outside", (showTab: (t: string) => void) => showTab("theme")],
    ] as const)("is dropped after %s", async (_, supersede) => {
      const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
      const { showTab } = renderView("diff");
      await search("passkey", "row-passkeys");
      await supersede(showTab);
      showTab("devices");
      const heading = await screen.findByRole("heading", { name: "Passkeys" });
      await frames();
      expect(scroll.mock.contexts).not.toContain(heading);
      expect(heading.classList.contains("animate-settings-highlight")).toBe(false);
    });
  });

  describe("a row hit chosen from the phone's section list while settings load", () => {
    let resolveSettings: (settings: Awaited<ReturnType<typeof api.fetchSettings>>) => void = () => {};
    beforeEach(() => {
      vi.mocked(api.fetchSettings).mockImplementation(
        () =>
          new Promise((resolve) => {
            resolveSettings = resolve;
          }),
      );
      // The list keeps rendering the last tab, hidden, under it.
      localStorage.setItem("aoe-settings-last-tab", "diff");
    });
    afterEach(() => {
      vi.mocked(api.fetchSettings).mockImplementation(() => Promise.resolve({ sandbox: {}, updates: {} }));
      vi.restoreAllMocks();
    });
    const anchor = () => document.querySelector('[data-settings-anchor="diff-split"]');
    const frames = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
    const pickFromList = async (showTab: (t: string | null) => void) => {
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "side-by-side" } });
      fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-split"));
      // The jump's route arrives; Diff still waits on settings.
      showTab("diff");
      expect(anchor()).toBeNull();
    };

    it("is revealed when its page renders, having moved there from the list", async () => {
      const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
      const { showTab } = renderView(null);
      await pickFromList(showTab);
      resolveSettings({ sandbox: {}, updates: {} } as Awaited<ReturnType<typeof api.fetchSettings>>);
      await waitFor(() => expect(scroll.mock.contexts).toContain(anchor()));
      expect(anchor()!.classList.contains("animate-settings-highlight")).toBe(true);
    });

    it.each([
      [
        "its back button",
        (showTab: (t: string | null) => void, onShowList: () => void) => {
          fireEvent.click(screen.getByRole("button", { name: "All settings" }));
          expect(onShowList).toHaveBeenCalled();
          // The host routes back to the list.
          showTab(null);
        },
      ],
      ["a route change from outside", (showTab: (t: string | null) => void) => showTab(null)],
    ] as const)("is dropped on returning to the list by %s, though Diff renders under it", async (_, back) => {
      const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
      const { showTab, onShowList } = renderView(null);
      await pickFromList(showTab);
      back(showTab, onShowList);
      resolveSettings({ sandbox: {}, updates: {} } as Awaited<ReturnType<typeof api.fetchSettings>>);
      await waitFor(() => expect(anchor()).not.toBeNull());
      await frames();
      expect(scroll.mock.contexts).not.toContain(anchor());
      expect(anchor()!.classList.contains("animate-settings-highlight")).toBe(false);
    });
  });

  it("a row hit is dropped on Back to an earlier entry of the same tab, its row still loading", async () => {
    let resolveSettings: (settings: Awaited<ReturnType<typeof api.fetchSettings>>) => void = () => {};
    vi.mocked(api.fetchSettings).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveSettings = resolve;
        }),
    );
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    try {
      const { onSelectTab, showTab } = renderView("diff", undefined, "entry-1");
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "side-by-side" } });
      fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-split"));
      expect(onSelectTab).toHaveBeenCalledWith("diff");
      // The jump pushes a second Diff entry, then Back returns to the first: the tab never changes.
      showTab("diff", "entry-2");
      showTab("diff", "entry-1");
      resolveSettings({ sandbox: {}, updates: {} } as Awaited<ReturnType<typeof api.fetchSettings>>);
      const anchor = () => document.querySelector('[data-settings-anchor="diff-split"]');
      await waitFor(() => expect(anchor()).not.toBeNull());
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      expect(scroll.mock.contexts).not.toContain(anchor());
      expect(anchor()!.classList.contains("animate-settings-highlight")).toBe(false);
    } finally {
      vi.mocked(api.fetchSettings).mockImplementation(() => Promise.resolve({ sandbox: {}, updates: {} }));
      scroll.mockRestore();
    }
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
