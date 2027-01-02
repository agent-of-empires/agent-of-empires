// @vitest-environment jsdom
import { useLayoutEffect } from "react";
import { cleanup, render, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PluginUiEntry } from "../api";
import { isPluginPaneId, usePluginPanes } from "../pluginPanes";
import { PluginUiProvider } from "../pluginUiContext";

const { entriesRef } = vi.hoisted(() => ({ entriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({
    entries: structuredClone(entriesRef.current),
    revisions: {},
    generation: 0,
    pages: null,
    isRefreshing: false,
    poke: () => {},
  }),
}));
afterEach(cleanup);

function set(entries: PluginUiEntry[]) {
  entriesRef.current = entries;
}

describe("usePluginPanes", () => {
  it("does not commit for excluded session panes but follows selected metadata and session changes", () => {
    const committed = vi.fn();
    const pane = (session_id: string, title: string, extra = {}): PluginUiEntry => ({
      plugin_id: "gh",
      slot: "pane",
      id: "main",
      session_id,
      payload: { title, ...extra },
    });
    function Shell({ sessionId }: { sessionId: string | null }) {
      const panes = usePluginPanes(sessionId);
      useLayoutEffect(() => {
        committed(panes);
      });
      return <h1>{panes[0]?.title ?? "No pane"}</h1>;
    }
    const selected = pane("s1", "Selected");
    set([selected, pane("s2", "Other")]);
    const child = <Shell sessionId="s1" />;
    const view = render(<PluginUiProvider>{child}</PluginUiProvider>);
    committed.mockClear();
    set([selected, pane("s2", "Changed", { icon: "git-pull-request", default_location: "bottom" })]);
    view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    expect(committed).not.toHaveBeenCalled();
    expect(view.getByRole("heading").textContent).toBe("Selected");

    set([pane("s1", "Renamed", { icon: "git-pull-request", default_location: "bottom" }), pane("s2", "Changed")]);
    view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    expect(committed).toHaveBeenCalledTimes(1);
    expect(committed.mock.lastCall![0][0]).toMatchObject({ title: "Renamed", defaultDock: "bottom" });
    expect(committed.mock.lastCall![0][0].icon).toBeDefined();
    set([pane("s1", "Renamed"), pane("s2", "Changed")]);
    view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    expect(committed).toHaveBeenCalledTimes(2);
    expect(committed.mock.lastCall![0][0]).toMatchObject({ title: "Renamed", defaultDock: "right" });
    expect(committed.mock.lastCall![0][0].icon).toBeUndefined();
    view.rerender(
      <PluginUiProvider>
        <Shell sessionId="s2" />
      </PluginUiProvider>,
    );
    expect(view.getByRole("heading").textContent).toBe("Changed");
    view.rerender(
      <PluginUiProvider>
        <Shell sessionId={null} />
      </PluginUiProvider>,
    );
    expect(view.getByRole("heading").textContent).toBe("No pane");
  });

  it("derives namespaced panes for the session with title + default dock", () => {
    set([
      {
        plugin_id: "gh",
        slot: "pane",
        id: "main",
        session_id: "s1",
        payload: { title: "GitHub", default_location: "bottom" },
      },
      { plugin_id: "gh", slot: "pane", id: "other", session_id: "s2", payload: { title: "Nope" } },
      { plugin_id: "gh", slot: "detail-badge", id: "b", session_id: "s1", payload: { text: "x" } },
    ]);
    const { result } = renderHook(() => usePluginPanes("s1"), { wrapper: PluginUiProvider });
    expect(result.current).toHaveLength(1);
    expect(result.current[0]).toMatchObject({
      id: "plugin:gh:main",
      pluginId: "gh",
      title: "GitHub",
      defaultDock: "bottom",
    });
    expect(isPluginPaneId(result.current[0]!.id)).toBe(true);
  });
});
