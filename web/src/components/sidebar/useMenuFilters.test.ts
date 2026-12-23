import { expect, it } from "vitest";
import type { ProjectInfo } from "../../lib/types";
import { projectLabeller } from "./useMenuFilters";

it.each([
  ["one folder apart", ["/work/a/api", "/work/b/api"], ["api (a)", "api (b)"]],
  ["two folders apart", ["/home/one/work/api", "/home/two/work/api"], ["api (one/work)", "api (two/work)"]],
  ["one path ends with the other", ["/work/api", "/home/work/api"], ["api (/work)", "api (home/work)"]],
  ["no repeat", ["/work/a/api", "/work/a/web"], [undefined, undefined]],
])("tells same-named Projects apart: %s", (_n, paths, chips) => {
  const label = projectLabeller(paths, []);
  expect(paths.map((p) => label(p).chipLabel)).toEqual(chips);
});

it("falls back to the whole path when the folders above are the same", () => {
  const paths = ["/work/api", "/work/web"];
  const projects = paths.map((path) => ({ path, name: "app" }) as ProjectInfo);
  expect(paths.map((p) => projectLabeller(paths, projects)(p).chipLabel)).toEqual([
    "app (/work/api)",
    "app (/work/web)",
  ]);
});
