import { describe, expect, it } from "vitest";
import { snapForPointer, type SidebarSnap } from "./useSidebarWidth";

describe("snapForPointer", () => {
  it.each<[number, SidebarSnap]>([
    [600, { mode: "full", width: 480 }],
    [321.4, { mode: "full", width: 321 }],
    // Between the snap point and the minimum the sidebar holds at the minimum.
    [200, { mode: "full", width: 200 }],
    [144, { mode: "full", width: 200 }],
    [143, { mode: "compact" }],
    [44, { mode: "compact" }],
    [43, { mode: "closed" }],
    [-20, { mode: "closed" }],
  ])("x=%d", (x, expected) => {
    expect(snapForPointer(x)).toEqual(expected);
  });
});
