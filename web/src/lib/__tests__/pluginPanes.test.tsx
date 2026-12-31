// @vitest-environment jsdom
import { renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { PluginUiEntry } from "../api";
import { isPluginPaneId, usePluginPanes } from "../pluginPanes";

const { entriesRef } = vi.hoisted(() => ({ entriesRef: { current: [] as PluginUiEntry[] } }));
vi.mock("../pluginUiContext", () => ({ usePluginPaneEntries: () => entriesRef.current }));

function set(entries: PluginUiEntry[]) {
  entriesRef.current = entries;
}

describe("usePluginPanes", () => {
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
    const { result } = renderHook(() => usePluginPanes("s1"));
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
