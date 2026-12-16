// @vitest-environment jsdom
// Settings tab intros (#4594): shown until folded, folds kept in synced web UI state, reopen from "About".

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import { hydrateWebUiStateFromServer } from "../../lib/webUiSync";
import * as api from "../../lib/api";

const SCHEMA = [
  {
    section: "worktree",
    field: "enabled",
    label: "Enabled by Default",
    widget: { kind: "toggle" },
    advanced: false,
    category: "worktree",
    description: "",
    web_write: { policy: "allow" },
    profile_overridable: true,
    validation: { rule: "none" },
  },
];

vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchSettings: vi.fn(() => Promise.resolve({ worktree: {}, sandbox: {} })),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  getWebUiState: vi.fn(),
}));

const KEY = (id: string) => `aoe-settings-intro-${id}`;

const renderTab = (tab: string, readOnly = false) =>
  render(
    <SettingsView
      onClose={() => {}}
      tab={tab}
      onSelectTab={() => {}}
      onServerAboutRefresh={() => {}}
      readOnly={readOnly}
    />,
  );

const intro = () => screen.queryByRole("region", { name: "About this tab" });
const about = () => screen.queryByRole("button", { name: "About this tab" });

beforeEach(async () => {
  localStorage.clear();
  // Intros wait for this page load's hydration to settle; null is an unreachable Daemon.
  vi.mocked(api.getWebUiState).mockResolvedValue(null);
  await hydrateWebUiStateFromServer();
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("Settings tab intros", () => {
  it("opens with Details collapsed, folds into About on Got it, and reopens from About", async () => {
    renderTab("worktrees");
    await waitFor(() => expect(intro()).not.toBeNull());
    expect(intro()?.textContent).toContain("own copy of the branch");
    expect(about()).toBeNull();

    const details = screen.getByRole("button", { name: "Details" });
    const detailText = screen.getByText(/path template expands/);
    expect(details.getAttribute("aria-expanded")).toBe("false");
    expect(detailText.hidden).toBe(true);
    fireEvent.click(details);
    expect(details.getAttribute("aria-expanded")).toBe("true");
    expect(detailText.hidden).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Got it" }));
    expect(intro()).toBeNull();
    expect(localStorage.getItem(KEY("worktree"))).toBe("folded");

    fireEvent.click(about() as HTMLElement);
    expect(intro()).not.toBeNull();
    // Reopening is local to this visit; the stored fold stays.
    expect(localStorage.getItem(KEY("worktree"))).toBe("folded");
  });

  it("keeps a read-only dashboard's fold on the device, where hydration can't undo it", async () => {
    localStorage.setItem(KEY("worktree"), "unfolded");
    renderTab("worktrees", true);
    await waitFor(() => expect(intro()).not.toBeNull());
    fireEvent.click(screen.getByRole("button", { name: "Got it" }));
    // The Daemon refuses read-only writes, so the synced key keeps its value.
    expect(localStorage.getItem(KEY("worktree"))).toBe("unfolded");
    expect(localStorage.getItem("aoe-local-settings-intro-worktree")).toBe("folded");

    vi.mocked(api.getWebUiState).mockResolvedValue({ [KEY("worktree")]: "unfolded" });
    await act(() => hydrateWebUiStateFromServer());
    expect(about()).not.toBeNull();
  });
});
