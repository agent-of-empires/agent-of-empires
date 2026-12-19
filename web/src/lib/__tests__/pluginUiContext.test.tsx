// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { PluginUiEntry } from "../api";
import { PluginUiProvider, usePluginAttention } from "../pluginUiContext";

const { stateRef } = vi.hoisted(() => ({
  stateRef: { current: [] as PluginUiEntry[] },
}));
// Each render hands back freshly copied entries, as a poll with any changed entry does.
vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({
    entries: structuredClone(stateRef.current),
    revisions: {},
    isRefreshing: false,
    poke: () => {},
  }),
}));

const toned = (sessionId: string, tone: string): PluginUiEntry => ({
  plugin_id: "gh",
  slot: "row-column",
  id: "pr",
  session_id: sessionId,
  payload: { text: "PR", tone },
});

function mountAttention(entries: PluginUiEntry[]) {
  stateRef.current = entries;
  return renderHook(() => usePluginAttention(), { wrapper: PluginUiProvider });
}

describe("usePluginAttention (#4446)", () => {
  it("changes when a tone appears and again when it clears", () => {
    const { result, rerender } = mountAttention([]);
    const none = result.current;

    stateRef.current = [toned("a", "warn")];
    rerender();
    const warned = result.current;
    expect(warned).not.toBe(none);
    expect([...warned]).toEqual(["a"]);

    stateRef.current = [toned("a", "warn"), toned("b", "danger")];
    rerender();
    expect([...result.current]).toEqual(["a", "b"]);

    stateRef.current = [];
    rerender();
    expect(result.current.size).toBe(0);
  });
});
