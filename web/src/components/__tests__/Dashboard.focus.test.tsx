// @vitest-environment jsdom
import { useLayoutEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { Dashboard } from "../Dashboard";
import { makeSession } from "./fixtures";

// Dashboard reads only whether the suggestions show an item, and whether a plugin has a Home pane.
const live = vi.hoisted(() => ({ shows: false as boolean | null, panes: [] as unknown[], rerender: () => {} }));
vi.mock("../DashboardSuggestions", () => ({
  DashboardSuggestions: ({ onShowsItems }: { onShowsItems: (shows: boolean | null) => void }) => {
    useLayoutEffect(() => onShowsItems(live.shows));
    return null;
  },
}));
vi.mock("../plugin/PluginSlots", () => ({ PluginCards: () => null, PluginHomePanes: () => null }));
vi.mock("../../lib/pluginUi", () => ({ globalEntries: () => live.panes }));

afterEach(() => {
  cleanup();
  live.shows = false;
  live.panes = [];
});

function home() {
  const props = { sessions: [makeSession()], onSelectSession: () => {}, onNewSession: () => {} };
  const view = render(<Dashboard {...props} onPrepareSuggestion={() => {}} onViewAllSuggestions={() => {}} />);
  live.rerender = () =>
    view.rerender(<Dashboard {...props} onPrepareSuggestion={() => {}} onViewAllSuggestions={() => {}} />);
}

describe("Home action cards leaving under focus (#7059)", () => {
  it.each([
    ["New session", "a refresh shows a suggestion", () => (live.shows = true)],
    ["Docs", "a refresh shows a suggestion", () => (live.shows = true)],
    ["New session", "a plugin adds a Home pane", () => (live.panes = [{}])],
  ])("focus on %s moves to the heading when %s", (card, _why, update) => {
    home();
    screen.getByRole(card === "Docs" ? "link" : "button", { name: new RegExp(card) }).focus();
    act(() => {
      update();
      live.rerender();
    });
    expect(screen.queryByRole("link", { name: /Docs/ })).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole("heading", { level: 1 }));
  });

  it("leaves focus where the user moved it", () => {
    render(<input aria-label="elsewhere" />);
    home();
    screen.getByRole("button", { name: /New session/ }).focus();
    screen.getByLabelText("elsewhere").focus();
    act(() => {
      live.shows = true;
      live.rerender();
    });
    expect(document.activeElement).toBe(screen.getByLabelText("elsewhere"));
  });

  it("leaves focus on the page after a click on blank page, even when a refresh follows at once", () => {
    home();
    const card = screen.getByRole("button", { name: /New session/ });
    card.focus();
    fireEvent.pointerDown(document.body);
    card.blur();
    act(() => {
      live.shows = true;
      live.rerender();
    });
    expect(document.activeElement).toBe(document.body);
  });
});
