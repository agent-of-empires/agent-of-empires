// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SidebarSuggestions } from "../sidebar/SidebarSuggestions";
import type { SuggestionItem, SuggestionsSnapshot } from "../../lib/types";

const { fetchSuggestions, startSuggestion } = vi.hoisted(() => ({
  fetchSuggestions: vi.fn(),
  startSuggestion: vi.fn(),
}));

vi.mock("../../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/api")>()),
  fetchSuggestions,
  startSuggestion,
  fetchSuggestionProjects: () => Promise.resolve(null),
  fetchAgents: () => Promise.resolve(null),
  fetchSuggestionPresets: () => Promise.resolve(null),
}));

const mk = (n: number, over: Partial<SuggestionItem> = {}): SuggestionItem => ({
  id: `i${n}`,
  provider_id: "github",
  title: `Item ${n}`,
  reason: "Assigned to you",
  source_url: `https://example.test/${n}`,
  source_ref: `ex/${n}`,
  preview: "",
  project: "aoe",
  criterion: "assigned",
  draft: { title: `Item ${n}`, prompt: "p" },
  dismissed: false,
  ...over,
});
const snap = (items: SuggestionItem[], sidebar: boolean): SuggestionsSnapshot => ({
  items,
  providers: [{ id: "github", name: "GitHub", status: "ok", sources: [] }],
  prefs: {
    homepage: true,
    sidebar,
    refresh_minutes: 15,
    show_source_ref: true,
    provider_order: [],
  },
});
const ITEMS = [1, 2, 3, 4].map((n) => mk(n)).concat(mk(5, { dismissed: true }));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  localStorage.clear();
});

const renderIt = (props: Partial<Parameters<typeof SidebarSuggestions>[0]> = {}) => {
  const all = { onPrepare: vi.fn(), onViewAll: vi.fn(), onOpenSession: vi.fn(), ...props };
  render(<SidebarSuggestions {...all} />);
  return all;
};

describe("SidebarSuggestions", () => {
  it("starts collapsed, then lists up to 3 items and View all", async () => {
    const preparing = new Promise(() => {});
    startSuggestion.mockReturnValue(preparing);
    fetchSuggestions.mockResolvedValue(snap(ITEMS, true));
    const props = renderIt();
    const toggle = await screen.findByTestId("sidebar-suggested-toggle");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByTestId("sidebar-suggested-row")).toBeNull();

    fireEvent.click(toggle);
    const rows = screen.getAllByTestId("sidebar-suggested-row");
    expect(rows.map((r) => r.textContent)).toEqual([
      "Item 1Startex/1 · Assigned to you",
      "Item 2Startex/2 · Assigned to you",
      "Item 3Startex/3 · Assigned to you",
    ]);
    fireEvent.click(screen.getByTestId("sidebar-suggested-view-all"));
    expect(props.onViewAll).toHaveBeenCalled();
    fireEvent.click(rows[0]!);
    expect(startSuggestion).toHaveBeenCalledWith("github", "i1", {});
  });

  it("shows the hooks review when a start needs trust, and resumes with the approval", async () => {
    const fingerprint = { project_path: "/repo", base_hooks_hash: "base", hooks_hash: "repo", mcp_hash: null };
    startSuggestion
      .mockResolvedValueOnce({
        kind: "hooks_need_trust",
        review: { commands: { on_create: ["npm ci"] }, review_fingerprint: fingerprint },
      })
      .mockResolvedValueOnce({ kind: "started", sessionId: "s1", title: "Item 1" });
    fetchSuggestions.mockResolvedValue(snap(ITEMS, true));
    renderIt();
    fireEvent.click(await screen.findByTestId("sidebar-suggested-toggle"));
    fireEvent.click(screen.getAllByTestId("sidebar-suggested-row")[0]!);
    expect(await screen.findByText("npm ci")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Approve and start" }));
    await waitFor(() =>
      expect(startSuggestion).toHaveBeenLastCalledWith("github", "i1", {
        approve_hooks: true,
        review_fingerprint: fingerprint,
      }),
    );
  });
});
