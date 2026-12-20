import { expect, it } from "vitest";
import { keepUnshown, moveInShown } from "../sidebarReorder";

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
