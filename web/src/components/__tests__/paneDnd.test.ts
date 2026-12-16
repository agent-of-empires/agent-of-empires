import { describe, expect, it } from "vitest";

import { resolvePlacement, type PlacementOver, type RenderGroup } from "../paneDnd";

const groupsByDock: Record<"right" | "bottom", RenderGroup[]> = {
  right: [{ group: 0, tabs: ["diff", "terminal:0", "terminal:1"] }],
  bottom: [{ group: 0, tabs: ["plugin:p:a"] }],
};

function over(partial: Partial<PlacementOver>): PlacementOver {
  return { type: "pane-tab", dock: "right", group: 0, tabId: "diff", after: false, ...partial };
}

describe("resolvePlacement", () => {
  it("maps each drop zone to a placement", () => {
    const cases: [string, Partial<PlacementOver>, string, ReturnType<typeof resolvePlacement>][] = [
      // Base without the dragged terminal:1 is [diff, terminal:0].
      [
        "before the hovered tab on its leading half",
        { tabId: "diff", after: false },
        "terminal:1",
        { dock: "right", group: 0, index: 0 },
      ],
      [
        "after the hovered tab on its trailing half",
        { tabId: "diff", after: true },
        "terminal:1",
        { dock: "right", group: 0, index: 1 },
      ],
      // Base without the dragged diff is [terminal:0, terminal:1].
      ["append on a group strip", { type: "pane-group", tabId: "" }, "diff", { dock: "right", group: 0, index: 2 }],
      [
        "split before the hovered group",
        { type: "pane-split", side: "before", group: 0, tabId: "" },
        "diff",
        { dock: "right", group: 0, newGroup: true },
      ],
      [
        "split after the hovered group",
        { type: "pane-split", side: "after", group: 0, tabId: "" },
        "diff",
        { dock: "right", group: 1, newGroup: true },
      ],
      [
        "seed the first group on an empty dock",
        { type: "pane-empty-dock", dock: "bottom", group: 0, tabId: "" },
        "diff",
        { dock: "bottom", group: 0, newGroup: true },
      ],
      // Dropping terminal:0 (index 1) on itself must not append it.
      [
        "keep the slot when dropped on itself",
        { tabId: "terminal:0", after: true },
        "terminal:0",
        { dock: "right", group: 0, index: 1 },
      ],
      [
        "append for a stale hovered id",
        { dock: "bottom", group: 0, tabId: "ghost" },
        "diff",
        { dock: "bottom", group: 0, index: 1 },
      ],
    ];
    for (const [name, partial, dragged, expected] of cases) {
      expect(resolvePlacement(over(partial), dragged, groupsByDock), name).toEqual(expected);
    }
  });
});
