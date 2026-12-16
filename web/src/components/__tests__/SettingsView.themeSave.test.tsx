// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi, beforeEach } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { fetchSettings } from "../../lib/api";
import { SettingsView } from "../SettingsView";

const PROFILES = [
  { name: "main", is_default: true },
  { name: "other", is_default: false },
];

const THEME_SCHEMA = [
  {
    section: "theme",
    field: "name",
    category: "Theme",
    label: "Theme",
    description: "",
    widget: { kind: "custom", id: "theme-name" },
    web_write: { policy: "allow" },
    profile_overridable: false,
    validation: { rule: "none" },
    advanced: false,
  },
  {
    section: "theme",
    field: "color_mode",
    category: "Theme",
    label: "Color Mode",
    description: "",
    widget: {
      kind: "select",
      options: [
        { value: "truecolor", label: "Full color" },
        { value: "palette", label: "256 colors" },
      ],
    },
    web_write: { policy: "allow" },
    profile_overridable: false,
    tui_only: true,
    validation: { rule: "none" },
    advanced: false,
  },
  {
    section: "theme",
    field: "idle_decay_minutes",
    category: "Theme",
    label: "Idle Decay (minutes)",
    description: "",
    widget: { kind: "number", min: 0 },
    web_write: { policy: "allow" },
    profile_overridable: true,
    tui_only: true,
    web_tab: "layout",
    validation: { rule: "none" },
    advanced: false,
  },
];

const updateTheme = vi.fn((_patch: Record<string, unknown>) =>
  Promise.resolve("committed" as "committed" | "rejected" | "uncertain"),
);
const updateSettings = vi.fn(() => Promise.resolve("committed" as const));

vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(() => Promise.resolve({ theme: { name: "empire", idle_decay_minutes: 0 } })),
  getSettingsSchema: vi.fn(() => Promise.resolve(THEME_SCHEMA)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  createProfile: vi.fn(() => Promise.resolve(true)),
  renameProfile: vi.fn(() => Promise.resolve(true)),
  deleteProfile: vi.fn(() => Promise.resolve(true)),
  updateSettings: (updates: Record<string, unknown>, profile?: string) => updateSettings(updates, profile),
  updateTheme: (patch: Record<string, unknown>) => updateTheme(patch),
  fetchResolvedTheme: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() =>
    Promise.resolve([
      { name: "empire", label: "empire" },
      { name: "dracula", label: "dracula" },
      { name: "nord", label: "nord" },
    ]),
  ),
}));

const dispatchThemePickerChanged = vi.fn();
vi.mock("../../hooks/useResolvedTheme", () => ({
  dispatchThemePickerChanged: (name?: string) => dispatchThemePickerChanged(name),
  useCurrentTheme: () => null,
}));

const savedSettings = (name: string) => ({ theme: { name, idle_decay_minutes: 0 } });

function deferred<T>() {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

afterEach(() => {
  cleanup();
  vi.mocked(fetchSettings)
    .mockReset()
    .mockImplementation(() => Promise.resolve(savedSettings("empire")));
  updateTheme.mockClear();
  updateSettings.mockClear();
  dispatchThemePickerChanged.mockClear();
});

function renderThemeTab(profile?: string, tab: "theme" | "layout" = "theme") {
  return render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      profile={profile}
      onSelectTab={vi.fn()}
      onServerAboutRefresh={() => {}}
    />,
  );
}

/** A <select> that carries an <option> with this value. */
function selectWithOption(value: string): HTMLSelectElement {
  const found = Array.from(document.querySelectorAll<HTMLSelectElement>("select")).find((s) =>
    Array.from(s.options).some((o) => o.value === value),
  );
  if (!found) throw new Error(`no <select> has an option "${value}"`);
  return found;
}

/** Picks a theme in the swatch grid, once fetchThemes has filled it. */
async function pickTheme(name: string) {
  fireEvent.click(await screen.findByRole("radio", { name }));
}

/** The <input> rendered next to a unique field label. */
function inputByLabel(text: string): HTMLInputElement {
  const input = screen.getByText(text).closest("div")?.querySelector("input");
  if (!input) throw new Error(`no <input> under label "${text}"`);
  return input;
}

import { resetSettingsStore } from "../../lib/settingsStore";

beforeEach(resetSettingsStore);

describe("SettingsView theme tab save routing", () => {
  it("writes the theme name to /api/theme, not the profile", async () => {
    renderThemeTab();
    // The theme dropdown is populated asynchronously from fetchThemes.
    await pickTheme("dracula");
    await waitFor(() => expect(updateTheme).toHaveBeenCalledWith({ name: "dracula" }));
    expect(updateSettings).not.toHaveBeenCalled();
  });

  it("shows idle decay on Layout, not Theme, and saves it to the profile, not /api/theme", async () => {
    const theme = renderThemeTab();
    await screen.findByRole("radio", { name: "dracula" });
    expect(screen.queryByText("Idle Decay (minutes)")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Terminal UI/ }));
    await waitFor(() => selectWithOption("palette"));
    expect(screen.queryByText("Idle Decay (minutes)")).toBeNull();
    theme.unmount();

    renderThemeTab(undefined, "layout");
    fireEvent.click(await screen.findByRole("button", { name: /Terminal UI/ }));
    await screen.findByText("Idle Decay (minutes)");
    const idle = inputByLabel("Idle Decay (minutes)");
    fireEvent.focus(idle);
    fireEvent.change(idle, { target: { value: "5" } });
    fireEvent.blur(idle);
    await waitFor(() => expect(updateSettings).toHaveBeenCalledWith({ theme: { idle_decay_minutes: 5 } }, "main"));

    // The same row on another Profile saves to that Profile.
    await screen.findByRole("option", { name: "other" });
    fireEvent.change(screen.getByLabelText("Editing profile"), { target: { value: "other" } });
    await waitFor(() => expect(vi.mocked(fetchSettings)).toHaveBeenCalledWith("other"));
    // A Profile's first load replaces the page with its loading line, so the fold comes back closed.
    const fold = () => screen.getByRole("button", { name: /Terminal UI/ });
    await waitFor(() => expect(fold().getAttribute("aria-expanded")).toBe("false"));
    fireEvent.click(fold());
    await screen.findByText("Idle Decay (minutes)");
    const otherIdle = inputByLabel("Idle Decay (minutes)");
    fireEvent.focus(otherIdle);
    fireEvent.change(otherIdle, { target: { value: "7" } });
    fireEvent.blur(otherIdle);
    await waitFor(() => expect(updateSettings).toHaveBeenCalledWith({ theme: { idle_decay_minutes: 7 } }, "other"));
    expect(updateSettings).not.toHaveBeenCalledWith({ theme: { idle_decay_minutes: 7 } }, "main");
    expect(updateTheme).not.toHaveBeenCalled();
  });

  it("reports a rejected theme pick and never repaints", async () => {
    updateTheme.mockImplementationOnce(() => Promise.resolve("rejected"));
    renderThemeTab();
    await pickTheme("dracula");

    await screen.findByText("Failed to save, please try again");
    expect(dispatchThemePickerChanged).not.toHaveBeenCalled();
  });

  it("does not resend one profile's uncertain pick after a newer pick committed under another", async () => {
    const view = renderThemeTab("main");
    await screen.findByRole("radio", { name: "dracula" });
    const reconcile = deferred<ReturnType<typeof savedSettings>>();
    vi.mocked(fetchSettings).mockReturnValueOnce(reconcile.promise as never);
    updateTheme.mockImplementationOnce(() => Promise.resolve("uncertain"));
    await pickTheme("dracula");
    await waitFor(() => expect(updateTheme).toHaveBeenCalledTimes(1));

    view.rerender(
      <SettingsView
        onClose={() => {}}
        tab="theme"
        profile="alt"
        onSelectTab={vi.fn()}
        onServerAboutRefresh={() => {}}
      />,
    );
    await pickTheme("nord");
    await waitFor(() => expect(updateTheme).toHaveBeenCalledTimes(2));

    await act(async () => reconcile.resolve(savedSettings("empire")));
    await waitFor(() => expect(dispatchThemePickerChanged).toHaveBeenCalledWith("nord"));
    expect(updateTheme).toHaveBeenCalledTimes(2);
    expect(updateTheme).toHaveBeenLastCalledWith({ name: "nord" });
  });
});
