// @vitest-environment jsdom

import { createElement, createRef } from "react";
import type { iconNames as installedIconNames } from "lucide-react/dynamic";
import { act, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { PluginUiEntry, PluginUiSlot } from "../api";
import { lucideIcon, sessionEntries, validColor } from "../pluginUi";

const { rendererLoad, rendererChunk } = vi.hoisted(() => ({
  rendererLoad: vi.fn(),
  rendererChunk: Promise.withResolvers<void>(),
}));
vi.mock("lucide-react/dynamic", async () => {
  rendererLoad();
  await rendererChunk.promise;
  return {};
});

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
  it("validates installed names without fetching and keeps controls visible after an import failure", async () => {
    // Read the authoritative registry independently of the mocked browser import.
    const { iconNames } = await vi.importActual<{ iconNames: typeof installedIconNames }>("lucide-react/dynamic");
    for (const name of iconNames) expect(lucideIcon(name), name).toBeDefined();
    expect(lucideIcon("alarm-check")).toBeDefined(); // supported alias, not a canonical component name
    expect(lucideIcon("bell")).toBe(lucideIcon("bell"));
    expect(lucideIcon(undefined)).toBeUndefined();
    expect(lucideIcon("")).toBeUndefined();
    expect(lucideIcon("not-a-real-icon")).toBeUndefined();
    expect(rendererLoad).not.toHaveBeenCalled();

    const Icon = lucideIcon("bell")!;
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const ref = createRef<SVGSVGElement>();
      const control = (Glyph: typeof Icon, label: string) =>
        createElement("button", { "aria-label": label }, createElement(Glyph, { ref }));
      const { rerender } = render(control(Icon, "Bell"));
      await waitFor(() => expect(rendererLoad).toHaveBeenCalledOnce());
      await act(async () => rendererChunk.reject(new Error("icon chunk failed")));
      await waitFor(() => expect(ref.current?.classList.contains("lucide-puzzle")).toBe(true));

      rerender(control(lucideIcon("alarm-check")!, "Checked"));
      expect(ref.current?.classList.contains("lucide-puzzle")).toBe(true);
      expect(screen.getByRole("button", { name: "Checked" }).contains(ref.current)).toBe(true);
    } finally {
      error.mockRestore();
    }
  });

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
