import { describe, expect, it } from "vitest";
import { arrangeGroups, groupMove, groupPathComparator, restoreGroups } from "./groupOrder";
import { compareNames } from "./sidebarSort";

describe("groupPathComparator", () => {
  it("orders a tree as listed, parents first, unlisted siblings after by name", () => {
    const order = ["b", "b/z", "b/a", "a"];
    const paths = ["a", "b/a", "Loose", "b", "b/new", "b/z", "c"];
    expect([...paths].sort(groupPathComparator(order))).toEqual(["b", "b/z", "b/a", "b/new", "a", "c", "Loose"]);
  });
});

describe("groupMove", () => {
  const order = ["b", "b/z", "a", "b/a", "c"];
  it.each([
    // [active, over, after, direction, siblings sent, order]
    ["c", "b", false, "up", ["b", "c", "a"], ["c", "b/z", "b", "b/a", "a"]],
    ["b", "c", true, "down", ["a", "b", "c"], ["a", "b/z", "c", "b/a", "b"]],
    ["b/a", "b/z", false, "up", ["b/z", "b/a"], ["b", "b/a", "a", "b/z", "c"]],
  ] as const)("moves %s next to %s in one request", (active, over, after, direction, siblings, next) => {
    expect(groupMove(order, order, active, over, after)).toEqual({ direction, siblings, order: next });
  });
});

describe("arrangeGroups", () => {
  it("puts each sibling set in order with one move, skipping sets already in order", () => {
    const order = ["zeta", "zeta/b", "zeta/a", "alpha", "mid/x"];
    const moves = arrangeGroups(order, [...order, "new"], compareNames);
    expect(moves).toEqual([
      {
        path: "alpha",
        move: {
          direction: "up",
          siblings: ["new", "alpha", "zeta"],
          order: ["alpha", "zeta/b", "zeta/a", "new", "mid/x", "zeta"],
        },
      },
      {
        path: "zeta/a",
        move: {
          direction: "up",
          siblings: ["zeta/b", "zeta/a"],
          order: ["alpha", "zeta/a", "zeta/b", "new", "mid/x", "zeta"],
        },
      },
    ]);
    expect(arrangeGroups(["a", "b"], ["a", "b"], compareNames)).toEqual([]);
  });
});

describe("restoreGroups", () => {
  it("puts back only the Groups a change listed, leaving another Client's in its slot", () => {
    const moves = restoreGroups(["c", "a", "b"], ["b", "a"], ["a", "b"]);
    expect(moves).toEqual([{ path: "b", move: { direction: "up", siblings: ["a", "b"], order: ["c", "b", "a"] } }]);
  });
});
