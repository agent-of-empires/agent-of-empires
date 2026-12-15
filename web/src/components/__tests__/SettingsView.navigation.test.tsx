// @vitest-environment jsdom

import { afterEach, describe, expect, it, onTestFinished, vi, beforeEach } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import { NavigationType } from "react-router-dom";
import * as api from "../../lib/api";
import type { SuggestionsSnapshot } from "../../lib/types";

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

// Search offers the Passkeys row only where the browser can add one.
vi.mock("../../lib/passkeySupport", () => ({ passkeysSupported: () => true }));
vi.mock("../settings/LogsSettings", () => ({ LogsSettings: () => <div data-testid="logs-viewer" /> }));

afterEach(() => {
  cleanup();
  localStorage.clear();
});

function renderView(
  tab: string | null,
  field?: string,
  mode: { readOnly?: boolean; cityhall?: boolean; historyKey?: string; daemonPlatform?: string } = {},
) {
  const onSelectTab = vi.fn();
  const onShowList = vi.fn();
  let key = mode.historyKey;
  let navigationType: NavigationType | undefined;
  let platform = mode.daemonPlatform;
  let shown = tab;
  const view = (t: string | null) => (
    <SettingsView
      onClose={() => {}}
      tab={t}
      onSelectTab={onSelectTab}
      onShowList={onShowList}
      onServerAboutRefresh={() => {}}
      field={field}
      historyKey={key}
      navigationType={navigationType}
      readOnly={mode.readOnly}
      cityhall={mode.cityhall}
      daemonPlatform={platform}
    />
  );
  const { rerender } = render(view(tab));
  /** The route changing from outside, as browser Back does; `entry` is the history entry it lands on. */
  const showTab = (t: string | null, entry = key, type = NavigationType.Push) => {
    key = entry;
    navigationType = type;
    shown = t;
    rerender(view(t));
  };
  const setDaemonPlatform = (next: string | undefined) => {
    platform = next;
    rerender(view(shown));
  };
  return { onSelectTab, onShowList, showTab, setDaemonPlatform };
}

import { resetSettingsStore } from "../../lib/settingsStore";

const heading = () => screen.getByRole("heading", { level: 2 }).textContent;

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
    expect(within(list).getByText("Appearance")).toBeTruthy();
    fireEvent.click(within(list).getByRole("button", { name: /Notifications/ }));
    expect(onSelectTab).toHaveBeenCalledWith("notifications");

    cleanup();
    renderView(null);
    expect(heading()).toBe("Notifications");
  });

  it("a hand-written row hit opens its page and scrolls to and highlights the row", async () => {
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    const { onSelectTab } = renderView("layout");
    // The box is disabled until the schema loads.
    fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "tree file" } });
    fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-tree"));
    expect(onSelectTab).toHaveBeenCalledWith("layout");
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
      const { onSelectTab, showTab } = renderView("layout");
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
      const { showTab } = renderView("layout");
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
      localStorage.setItem("aoe-settings-last-tab", "layout");
    });
    afterEach(() => {
      vi.mocked(api.fetchSettings).mockImplementation(() => Promise.resolve(SETTINGS));
      vi.restoreAllMocks();
    });
    const anchor = () => document.querySelector('[data-settings-anchor="diff-split"]');
    const frames = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
    const pickFromList = async (showTab: (t: string | null) => void) => {
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "side-by-side" } });
      fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-split"));
      // The jump's route arrives; Layout still waits on settings.
      showTab("layout");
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
    ] as const)("is dropped on returning to the list by %s, though Layout renders under it", async (_, back) => {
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
      const { onSelectTab, showTab } = renderView("layout", undefined, { historyKey: "entry-1" });
      fireEvent.change(await screen.findByPlaceholderText("Search settings..."), { target: { value: "side-by-side" } });
      fireEvent.click(await screen.findByTestId("settings-search-hit-row-diff-split"));
      expect(onSelectTab).toHaveBeenCalledWith("layout");
      // The jump pushes a second Layout entry, then Back returns to the first: the tab never changes.
      showTab("layout", "entry-2");
      showTab("layout", "entry-1");
      resolveSettings({ sandbox: {}, updates: {} } as Awaited<ReturnType<typeof api.fetchSettings>>);
      const anchor = () => document.querySelector('[data-settings-anchor="diff-split"]');
      await waitFor(() => expect(anchor()).not.toBeNull());
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      expect(scroll.mock.contexts).not.toContain(anchor());
      expect(anchor()!.classList.contains("animate-settings-highlight")).toBe(false);
    } finally {
      vi.mocked(api.fetchSettings).mockImplementation(() => Promise.resolve(SETTINGS));
      scroll.mockRestore();
    }
  });

  describe("the settings shell", () => {
    it("renders the trash fields on Trash and leaves them off Defaults", async () => {
      renderView("defaults");
      await screen.findByText("smart_rename");
      expect(screen.queryByText("delete_to_trash")).toBeNull();
      cleanup();
      renderView("trash");
      await screen.findByText("delete_to_trash");
      expect(screen.queryByText("smart_rename")).toBeNull();
    });

    it("shows Idle & sleep's Keep Sessions running section for a Linux Daemon, with no Linux only tag", async () => {
      renderView("idle-and-sleep", undefined, { daemonPlatform: "linux" });
      await screen.findByText("enabled");
      expect(screen.getByText("Keep Sessions running")).toBeTruthy();
      expect(screen.queryByText("Linux only")).toBeNull();
    });

    it.each([["macos"], [undefined]])("opens no Idle & sleep page for a Daemon on %s", async (daemonPlatform) => {
      renderView("idle-and-sleep", undefined, { daemonPlatform });
      // The tab isn't offered, so the view falls back as for any page its sidebar lacks.
      await screen.findAllByText("Trash");
      expect(screen.queryAllByText("Idle & sleep")).toHaveLength(0);
      expect(screen.queryByText("Keep Sessions running")).toBeNull();
    });

    it.each([
      [false, true],
      [true, false],
    ])("read-only %s keeps Logs and its log level, showing the viewer: %s", async (readOnly, viewer) => {
      renderView("logs", undefined, { readOnly });
      await screen.findByText("level");
      expect(heading()).toBe("Logs");
      expect(!!screen.queryByTestId("logs-viewer")).toBe(viewer);
    });

    it.each(["agents", "agent-access", "hooks", "tui-keys-and-live-send"])(
      "has no %s page yet, so its URL falls back to the section list",
      (tab) => {
        renderView(tab);
        const list = screen.getByTestId("settings-section-list");
        expect(within(list).queryByRole("button", { name: /^(Agents|Agent access|Hooks|TUI keys)/ })).toBeNull();
      },
    );

    it("reopens a last page remembered under an earlier tab's id", () => {
      localStorage.setItem("aoe-settings-last-tab", "diff");
      renderView(null);
      expect(heading()).toBe("Layout");
    });

    it("shows the theme, Profile count and device count on the phone's list once each loads", async () => {
      vi.mocked(api.fetchDevices).mockResolvedValue([{}, {}, {}] as Awaited<ReturnType<typeof api.fetchDevices>>);
      try {
        renderView(null);
        const row = (name: RegExp) => within(screen.getByTestId("settings-section-list")).getByRole("button", { name });
        await waitFor(() => expect(row(/^Devices & passkeys/).textContent).toContain("3"));
        await waitFor(() => expect(row(/^Theme/).textContent).toContain("Zinc"));
        expect(row(/^Profiles/).textContent).toContain("1");
        expect(row(/^Security/).textContent).toBe("Security");
      } finally {
        vi.mocked(api.fetchDevices).mockResolvedValue([]);
      }
    });

    it("leaves a phone list value out when it fails to load", async () => {
      vi.mocked(api.fetchDevices).mockResolvedValueOnce(null);
      vi.mocked(api.fetchThemes).mockRejectedValueOnce(new Error("down"));
      renderView(null);
      const row = (name: RegExp) => within(screen.getByTestId("settings-section-list")).getByRole("button", { name });
      await waitFor(() => expect(row(/^Profiles/).textContent).toContain("1"));
      await waitFor(() => expect(api.fetchThemes).toHaveBeenCalled());
      expect(row(/^Devices & passkeys/).textContent).toBe("Devices & passkeys");
      expect(row(/^Theme/).textContent).toBe("Theme");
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

  describe("a page that becomes available while Settings is open", () => {
    const sidebarButton = (name: string) =>
      screen.getAllByRole("button", { name }).find((b) => !b.closest('[data-testid="settings-section-list"]'));
    const NO_PROVIDERS: SuggestionsSnapshot = {
      providers: [],
      items: [],
      prefs: { homepage: true, sidebar: true, refresh_minutes: 15, show_source_ref: false, provider_order: [] },
    };
    const sectionList = () => screen.queryByTestId("settings-section-list");
    const listRow = (name: string) => within(sectionList()!).getByRole("button", { name: new RegExp(`^${name}`) });
    afterEach(() => {
      vi.mocked(api.fetchSuggestions).mockImplementation(() => Promise.resolve(null));
      vi.unstubAllGlobals();
    });

    it.each([
      ["an Idle & sleep URL", "idle-and-sleep", null],
      ["an Idle & sleep URL with Idle & sleep remembered", "idle-and-sleep", "idle-and-sleep"],
      ["/settings with Idle & sleep remembered", null, "idle-and-sleep"],
    ])(
      "keeps the fallback page and its focus for %s when the platform arrives, until the page is picked",
      async (_, tab, stored) => {
        if (stored) localStorage.setItem("aoe-settings-last-tab", stored);
        const { onSelectTab, setDaemonPlatform, showTab } = renderView(tab, undefined, { historyKey: "k1" });
        const font = await waitFor(() => {
          const el = document.getElementById("font-family");
          expect(el).not.toBeNull();
          return el!;
        });
        font.focus();
        expect(screen.queryAllByText("Idle & sleep")).toHaveLength(0);

        setDaemonPlatform("linux");

        expect(heading()).toBe("Theme");
        expect(document.activeElement).toBe(font);
        expect(document.getElementById("font-family")).toBe(font);
        const idle = sidebarButton("Idle & sleep");
        expect(idle).toBeTruthy();

        fireEvent.click(idle!);
        expect(onSelectTab).toHaveBeenCalledWith("idle-and-sleep");
        if (!tab) showTab("idle-and-sleep", "k2");
        await waitFor(() => expect(heading()).toBe("Idle & sleep"));
        expect(screen.getByText("Keep Sessions running")).toBeTruthy();
      },
    );

    it("keeps the fallback page through a Profile switch made after the platform arrives", async () => {
      localStorage.setItem("aoe-settings-last-tab", "sandbox");
      vi.mocked(api.fetchProfiles).mockImplementation(() =>
        Promise.resolve([
          { name: "main", is_default: true },
          { name: "other", is_default: false },
        ]),
      );
      try {
        const { setDaemonPlatform, showTab } = renderView("idle-and-sleep", undefined, { historyKey: "k1" });
        await screen.findByRole("option", { name: "other" });
        expect(heading()).toBe("Sandbox");

        setDaemonPlatform("linux");
        expect(heading()).toBe("Sandbox");

        fireEvent.change(screen.getByLabelText("Editing profile"), { target: { value: "other" } });
        showTab("idle-and-sleep", "k2", NavigationType.Replace);
        await waitFor(() => expect(api.fetchSettings).toHaveBeenCalledWith("other"));
        expect(heading()).toBe("Sandbox");
      } finally {
        vi.mocked(api.fetchProfiles).mockImplementation(() => Promise.resolve([{ name: "main", is_default: true }]));
      }
    });

    it("shows the held page only once a navigation lands on it, never while another page is picked", () => {
      const { onSelectTab, setDaemonPlatform, showTab } = renderView("idle-and-sleep", undefined, { historyKey: "k1" });
      setDaemonPlatform("linux");

      fireEvent.click(sidebarButton("Sandbox")!);
      expect(onSelectTab).toHaveBeenCalledWith("sandbox");
      expect(heading()).not.toBe("Idle & sleep");
      showTab("sandbox", "k2");
      expect(heading()).toBe("Sandbox");

      showTab("idle-and-sleep", "k3");
      expect(heading()).toBe("Idle & sleep");
    });

    it("opens the held page when a push lands on the same URL, as the command palette does", () => {
      const { setDaemonPlatform, showTab } = renderView("idle-and-sleep", undefined, { historyKey: "k1" });
      setDaemonPlatform("linux");
      expect(heading()).toBe("Theme");

      showTab("idle-and-sleep", "k2");

      expect(heading()).toBe("Idle & sleep");
    });

    it("keeps a phone's section list when the platform arrives", () => {
      const { setDaemonPlatform } = renderView("idle-and-sleep");
      expect(sectionList()).not.toBeNull();

      setDaemonPlatform("linux");

      expect(sectionList()).not.toBeNull();
      expect(heading()).toBe("Theme");
    });

    it.each([
      ["a Suggestions URL", "suggestions", null],
      ["a remembered Suggestions page", null, "suggestions"],
    ])("opens %s on Suggestions from the first render, while its snapshot loads", (_, tab, stored) => {
      vi.mocked(api.fetchSuggestions).mockImplementation(() => new Promise(() => {}));
      if (stored) localStorage.setItem("aoe-settings-last-tab", stored);
      renderView(tab);
      expect(heading()).toBe("Suggestions");
      expect(screen.queryByText("Loading suggestions…")).not.toBeNull();
    });

    it.each([
      ["Theme", null],
      ["Sandbox", "sandbox"],
    ])("leaves Suggestions for %s once its snapshot arrives without providers", async (page, stored) => {
      vi.mocked(api.fetchSuggestions).mockImplementation(() => Promise.resolve(NO_PROVIDERS));
      if (stored) localStorage.setItem("aoe-settings-last-tab", stored);
      renderView("suggestions");
      expect(screen.queryByText("Loading suggestions…")).not.toBeNull();
      await waitFor(() => expect(heading()).toBe(page));
      expect(screen.queryByText("Loading suggestions…")).toBeNull();
      expect(sectionList()).not.toBeNull();
    });

    it("leaves Suggestions for Theme when a Retry finds no providers, focusing Theme's row", async () => {
      renderView("suggestions");
      const retry = await screen.findByRole("button", { name: "Retry" });
      vi.mocked(api.fetchSuggestions).mockImplementation(() => Promise.resolve(NO_PROVIDERS));
      retry.focus();
      fireEvent.click(retry);
      await waitFor(() => expect(heading()).toBe("Theme"));
      expect(sectionList()).not.toBeNull();
      expect(document.activeElement).toBe(listRow("Theme"));
    });

    it.each([
      ["a wide screen's sidebar", true, "suggestions", null],
      ["a phone's section list", false, null, "suggestions"],
    ])(
      "moves focus to Theme in %s when an empty snapshot withdraws the focused Suggestions button",
      async (_, wide, tab, stored) => {
        vi.stubGlobal("matchMedia", () => ({ matches: wide, addEventListener() {}, removeEventListener() {} }));
        const asked = new Promise<(s: SuggestionsSnapshot) => void>((started) =>
          vi.mocked(api.fetchSuggestions).mockImplementation(() => new Promise((answer) => started(answer))),
        );
        if (stored) localStorage.setItem("aoe-settings-last-tab", stored);
        renderView(tab);
        const navButton = wide ? sidebarButton : listRow;
        navButton("Suggestions")!.focus();

        (await asked)(NO_PROVIDERS);

        await waitFor(() => expect(heading()).toBe("Theme"));
        expect(document.activeElement).toBe(navButton("Theme"));
      },
    );

    it.each([
      ["after focus left Settings for the body", (_: HTMLElement) => (document.activeElement as HTMLElement).blur()],
      ["while focus sits outside Settings", (outside: HTMLElement) => outside.focus()],
      [
        "after focus left Settings for another control, then the body",
        (outside: HTMLElement) => {
          outside.focus();
          outside.blur();
        },
      ],
    ])("leaves focus alone %s when an empty snapshot withdraws Suggestions", async (_, leave) => {
      vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener() {}, removeEventListener() {} }));
      const asked = new Promise<(s: SuggestionsSnapshot) => void>((started) =>
        vi.mocked(api.fetchSuggestions).mockImplementation(() => new Promise((answer) => started(answer))),
      );
      renderView("suggestions");
      sidebarButton("Suggestions")!.focus();
      const outside = document.body.appendChild(document.createElement("input"));
      onTestFinished(() => outside.remove());
      leave(outside);
      const focused = document.activeElement;

      (await asked)(NO_PROVIDERS);

      await waitFor(() => expect(heading()).toBe("Theme"));
      expect(document.activeElement).toBe(focused);
    });

    it("moves focus to Theme when the window lost focus from the Suggestions button before an empty snapshot", async () => {
      vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener() {}, removeEventListener() {} }));
      const asked = new Promise<(s: SuggestionsSnapshot) => void>((started) =>
        vi.mocked(api.fetchSuggestions).mockImplementation(() => new Promise((answer) => started(answer))),
      );
      renderView("suggestions");
      const suggestions = sidebarButton("Suggestions")!;
      suggestions.focus();
      fireEvent.blur(suggestions);

      (await asked)(NO_PROVIDERS);

      await waitFor(() => expect(heading()).toBe("Theme"));
      expect(document.activeElement).toBe(sidebarButton("Theme"));
    });

    it("leaves Suggestions out of the sidebar of another page while its snapshot loads", () => {
      vi.mocked(api.fetchSuggestions).mockImplementation(() => new Promise(() => {}));
      localStorage.setItem("aoe-settings-last-tab", "suggestions");
      renderView("theme");
      expect(heading()).toBe("Theme");
      expect(screen.queryAllByRole("button", { name: "Suggestions" })).toHaveLength(0);
    });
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
      ["defaults", "acp.allowed_agents"],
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

    it("focuses the row once a later tab change brings its page, as a redirect that keeps the view mounted does", async () => {
      const scrollIntoView = vi.fn();
      Element.prototype.scrollIntoView = scrollIntoView;
      const { showTab } = renderView("updates", "sandbox.enabled_by_default");
      await screen.findByText("check_mode");
      expect(highlighted()).toBeNull();
      showTab("sandbox");
      await waitFor(() => expect(scrollIntoView).toHaveBeenCalled());
      expect(highlighted()?.getAttribute("data-settings-field")).toBe("sandbox.enabled_by_default");
    });

    it.each([["sandbox.nope"], ["updates.check_mode"]])("opens the tab without error for %s", async (field) => {
      renderView("sandbox", field);
      await screen.findByText("enabled_by_default");
      expect(highlighted()).toBeNull();
    });
  });
});
