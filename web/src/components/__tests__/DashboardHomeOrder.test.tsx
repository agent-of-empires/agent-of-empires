// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";

import { Dashboard } from "../Dashboard";
import type { PluginUiEntry } from "../../lib/api";
import type { SessionResponse, SuggestionsSnapshot } from "../../lib/types";

const { entries, fetchSuggestions } = vi.hoisted(() => ({
  entries: { current: [] as PluginUiEntry[] },
  fetchSuggestions: vi.fn(),
}));

vi.mock("../../lib/pluginUiContext", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/pluginUiContext")>()),
  usePluginUiEntries: () => entries.current,
}));
vi.mock("../../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/api")>()),
  fetchAgents: () => Promise.resolve(null),
  fetchSuggestionPresets: () => Promise.resolve(null),
  fetchSuggestions,
}));

const HOME_PANE: PluginUiEntry = {
  plugin_id: "acme.disk",
  slot: "home-pane",
  id: "d",
  payload: { title: "Disk", body: "42% used" },
};
const SESSION = {
  id: "a",
  title: "t",
  project_path: "/repo",
  main_repo_path: "/repo",
  status: "Idle",
  archived_at: null,
  snoozed_until: null,
  trashed_at: null,
} as SessionResponse;
const snapshot = (titles: string[], dismissed = false): SuggestionsSnapshot => ({
  items: titles.map((title, i) => ({
    id: `i${i}`,
    provider_id: "github",
    title,
    reason: "Assigned to you",
    source_url: `https://example.test/${i}`,
    source_ref: `ex/${i}`,
    preview: "",
    project: "aoe",
    criterion: "assigned",
    draft: { title, prompt: "p" },
    dismissed,
  })),
  providers: [{ id: "github", name: "GitHub", status: "ok", enabled: true, sources: [] }],
  prefs: { homepage: true, sidebar: false, refresh_minutes: 15, show_source_ref: true, provider_order: [] },
});

const renderHome = (sessions: SessionResponse[]) =>
  render(
    <Dashboard
      sessions={sessions}
      onNewSession={vi.fn()}
      onSelectSession={vi.fn()}
      onPrepareSuggestion={vi.fn()}
      onViewAllSuggestions={vi.fn()}
    />,
  );
const newSessionPane = () => screen.queryByRole("button", { name: /Pick a project, then launch/ });

afterEach(() => {
  cleanup();
  entries.current = [];
  vi.clearAllMocks();
});

describe("Dashboard home", () => {
  it("puts a plugin home pane above Suggested sessions", async () => {
    entries.current = [HOME_PANE];
    fetchSuggestions.mockResolvedValue(snapshot(["Fix the build"]));
    renderHome([SESSION]);
    await screen.findByText("Fix the build");
    const pane = screen.getByTestId("plugin-home-panes");
    const suggestions = screen.getByRole("region", { name: "Suggested sessions" });
    expect(pane.compareDocumentPosition(suggestions) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("holds the action panes until suggestions answer, so they never flash in and out", async () => {
    let answer: (s: SuggestionsSnapshot) => void = () => {};
    fetchSuggestions.mockReturnValue(new Promise<SuggestionsSnapshot>((resolve) => (answer = resolve)));
    renderHome([SESSION]);
    await vi.waitFor(() => expect(fetchSuggestions).toHaveBeenCalled());
    expect(newSessionPane()).toBeNull();
    answer(snapshot([]));
    await vi.waitFor(() => expect(newSessionPane()).not.toBeNull());
  });

  it("shows the action panes only until the page has sessions and other content", async () => {
    const cases: {
      name: string;
      sessions: SessionResponse[];
      panes: PluginUiEntry[];
      items: string[];
      dismissed?: boolean;
      shown: boolean;
    }[] = [
      { name: "sessions and a home pane", sessions: [SESSION], panes: [HOME_PANE], items: [], shown: false },
      { name: "sessions and suggestions", sessions: [SESSION], panes: [], items: ["Fix the build"], shown: false },
      { name: "no sessions", sessions: [], panes: [HOME_PANE], items: ["Fix the build"], shown: true },
      { name: "sessions alone", sessions: [SESSION], panes: [], items: [], shown: true },
      {
        name: "sessions and only dismissed suggestions",
        sessions: [SESSION],
        panes: [],
        items: ["Fix the build"],
        dismissed: true,
        shown: true,
      },
    ];
    for (const c of cases) {
      entries.current = c.panes;
      fetchSuggestions.mockResolvedValue(snapshot(c.items, c.dismissed));
      renderHome(c.sessions);
      // Settle the load first: while it is out, every case holds the panes back.
      await act(() => fetchSuggestions.mock.results[0].value);
      // With no sessions the empty state's own button stands in for the pane.
      const newSession = c.sessions.length > 0 ? newSessionPane() : screen.queryByTestId("dashboard-new-session");
      expect({ name: c.name, newSession: !!newSession }).toEqual({ name: c.name, newSession: c.shown });
      if (c.sessions.length > 0) {
        expect({ name: c.name, docs: !!screen.queryByText("Docs") }).toEqual({ name: c.name, docs: c.shown });
      }
      cleanup();
      vi.clearAllMocks();
    }
  });
});
