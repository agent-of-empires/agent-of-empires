import { expect, it } from "vitest";
import { dropTargetAmongSiblings, keepUnshown, moveInShown, withShown, type ListRow } from "../sidebarReorder";

it("keeps each saved id the screen lacks after its saved predecessor", () => {
  for (const [shown, saved, expected] of [
    [
      ["b", "a"],
      ["x", "a", "b"],
      ["x", "b", "a"],
    ],
    [
      ["b", "a"],
      ["a", "x", "b"],
      ["b", "a", "x"],
    ],
    [
      ["new", "b", "a"],
      ["a", "b", "x"],
      ["new", "b", "x", "a"],
    ],
    [
      ["a", "new"],
      ["x", "a"],
      ["x", "a", "new"],
    ],
    [["a"], [], ["a"]],
  ]) {
    expect(keepUnshown(shown!, saved!), `${shown} over ${saved}`).toEqual(expected);
  }
});

it("reads a drop in the order on screen and gives the moved rows back their saved places", () => {
  // Nesting shows the saved [child, other, parent] as [other, parent, child]: other dropped below child goes last.
  expect(moveInShown(["child", "other", "parent"], ["other", "parent", "child"], "other", "child", true)).toEqual([
    "parent",
    "child",
    "other",
  ]);
  // A row of another list, or one a filter hides, keeps its place.
  expect(moveInShown(["child", "x", "other", "parent"], ["other", "parent", "child"], "child", "other", false)).toEqual(
    ["child", "x", "other", "parent"],
  );
  expect(moveInShown(["b", "x", "a"], ["a", "b"], "b", "a", false)).toEqual(["b", "x", "a"]);
  expect(moveInShown(["b", "x", "a"], ["a", "b"], "a", "b", true)).toEqual(["b", "x", "a"]);
  expect(moveInShown(["a", "x", "b"], ["a", "b"], "a", "b", true)).toEqual(["b", "x", "a"]);
});

it("drops a row on the sibling that holds the row under it, and a child outside its family on none", () => {
  // [P, C1, G, C2, B]: C1 and C2 under P, G under C1.
  const rows: ListRow[] = [
    { key: "P", workspaceId: "p" },
    { key: "C1", workspaceId: "c1", parentKey: "P" },
    { key: "G", workspaceId: "g", parentKey: "C1" },
    { key: "C2", workspaceId: "c2", parentKey: "P" },
    { key: "B", workspaceId: "b" },
  ];
  const target = (over: string, parentKey?: string) => dropTargetAmongSiblings(rows, over, parentKey)?.key;
  expect(target("C2")).toBe("P");
  expect(target("G")).toBe("P");
  expect(target("B")).toBe("B");
  expect(target("G", "P")).toBe("C1");
  expect(target("C2", "P")).toBe("C2");
  expect(target("B", "P")).toBeUndefined();
  expect(target("P", "P")).toBeUndefined();
  expect(target("missing")).toBeUndefined();
});

it("puts the shown rows the saved order lacks before the first shown row it lists, leaving the rest in place", () => {
  expect(withShown(["a", "b", "pin"], ["n", "a", "b"])).toEqual(["n", "a", "b", "pin"]);
  expect(withShown(["pin", "a"], ["n", "m", "a"])).toEqual(["pin", "n", "m", "a"]);
  expect(withShown(["pin"], ["n"])).toEqual(["pin", "n"]);
  expect(withShown(["a", "b"], ["b", "a"])).toEqual(["a", "b"]);
});
