import { describe, expect, it } from "vitest";
import type { PluginUiEntry, PluginUiSlot } from "../api";
import { sessionEntries, validColor } from "../pluginUi";

function entry(slot: PluginUiSlot, over: Partial<PluginUiEntry> = {}): PluginUiEntry {
  return {
    plugin_id: "acme.kit",
    slot,
    id: "x",
    payload: {},
    ...over,
  };
}

describe("pluginUi selectors", () => {
  it("sessionEntries scopes to one session and is empty for a missing id", () => {
    const entries = [
      entry("row-badge", { id: "a", session_id: "s1" }),
      entry("row-badge", { id: "b", session_id: "s2" }),
      entry("row-badge", { id: "c" }), // global, excluded
    ];
    expect(sessionEntries(entries, "row-badge", "s1").map((e) => e.id)).toEqual(["a"]);
    expect(sessionEntries(entries, "row-badge", undefined)).toEqual([]);
    expect(sessionEntries(entries, "row-badge", "gone")).toEqual([]);
  });

  it("validColor accepts only hex literals and normalizes them", () => {
    expect(validColor("#8957E5")).toBe("#8957e5");
    expect(validColor("#abc")).toBe("#aabbcc"); // shorthand expanded
    expect(validColor("red")).toBeUndefined();
    expect(validColor("rgb(1,2,3)")).toBeUndefined();
    expect(validColor("var(--x)")).toBeUndefined();
    expect(validColor("# <script>")).toBeUndefined();
    expect(validColor(123)).toBeUndefined();
  });
});
