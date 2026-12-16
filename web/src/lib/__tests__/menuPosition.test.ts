// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { clampMenuPosition } from "../menuPosition";

describe("clampMenuPosition", () => {
  it.each<[string, number, number, number, number, number | undefined, { x: number; y: number }]>([
    ["fits at the cursor", 100, 100, 200, 300, undefined, { x: 100, y: 100 }],
    ["overflows the bottom", 100, 750, 200, 300, undefined, { x: 100, y: 800 - 300 - 8 }],
    ["overflows the right", 950, 100, 200, 300, undefined, { x: 1000 - 200 - 8, y: 100 }],
    ["overflows the corner", 950, 750, 200, 300, undefined, { x: 1000 - 200 - 8, y: 800 - 300 - 8 }],
    ["is taller than the viewport", 50, 50, 200, 5000, undefined, { x: 50, y: 8 }],
    ["uses a custom margin", 950, 100, 200, 100, 16, { x: 1000 - 200 - 16, y: 100 }],
    ["has negative anchors", -50, -30, 200, 300, undefined, { x: 8, y: 8 }],
  ])("menu that %s", (_name, x, y, menuWidth, menuHeight, margin, expected) => {
    expect(
      clampMenuPosition({ x, y, menuWidth, menuHeight, viewportWidth: 1000, viewportHeight: 800, margin }),
    ).toEqual(expected);
  });
});
