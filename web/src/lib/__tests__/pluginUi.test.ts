import { describe, expect, it } from "vitest";
import type { PluginUiEntry, PluginUiSlot } from "../api";
import { buildSortValueMap, facetValueIndex, sessionEntries, sessionMatchesFacets, validColor } from "../pluginUi";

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

describe("pluginUi sort-key / filter-facet (#2401)", () => {
  it("buildSortValueMap scopes to the same plugin_id and column", () => {
    const entries = [
      entry("row-column", { id: "col", session_id: "s1", payload: { sort_value: 1 } }),
      entry("row-column", { id: "col", session_id: "s2", payload: { sort_value: 2 } }),
      entry("row-column", { id: "col", session_id: "s3", plugin_id: "other.kit", payload: { sort_value: 9 } }),
      entry("row-column", { id: "elsewhere", session_id: "s4", payload: { sort_value: 5 } }),
    ];
    const map = buildSortValueMap(entries, "acme.kit", "col");
    expect([...map.entries()].sort()).toEqual([
      ["s1", 1],
      ["s2", 2],
    ]);
  });

  it("sessionMatchesFacets ANDs across facets and ORs within one (same-plugin column)", () => {
    const entries = [
      entry("row-column", { id: "st", session_id: "s1", payload: { filter_values: ["run"] } }),
      entry("row-column", { id: "lang", session_id: "s1", payload: { filter_values: ["rust"] } }),
      entry("row-column", { id: "st", session_id: "s2", payload: { filter_values: ["idle"] } }),
    ];
    const facetStatus = { pluginId: "acme.kit", column: "st", values: new Set(["run", "idle"]) };
    const facetLang = { pluginId: "acme.kit", column: "lang", values: new Set(["rust"]) };
    const index = facetValueIndex(entries);
    expect(sessionMatchesFacets(index, "s1", [facetStatus, facetLang])).toBe(true);
    expect(sessionMatchesFacets(index, "s2", [facetStatus, facetLang])).toBe(false);
    expect(sessionMatchesFacets(index, "s2", [facetStatus])).toBe(true);
    expect(sessionMatchesFacets(index, "s2", [])).toBe(true);
  });
});
