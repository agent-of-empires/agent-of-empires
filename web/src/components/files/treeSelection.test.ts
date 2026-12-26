import { describe, expect, it } from "vitest";
import { movedSelection, reopenedSelection, repoFolder, treePathOf } from "./treeSelection";

const session = {
  project_path: "/ws/",
  workspace_repos: [
    { name: "api", source_path: "/src/api", branch: "b", worktree_path: "/ws/api" },
    { name: "far", source_path: "/src/far", branch: "b", worktree_path: "/elsewhere/far" },
  ],
};
const folderOf = (repoName: string) => repoFolder(session, repoName);

describe("tree selection", () => {
  it("names a Workspace Diff pick by its path in the Files tree", () => {
    expect(treePathOf({ path: "a.rs", repoName: "api" }, folderOf)).toBe("api/a.rs");
    expect(treePathOf({ path: "a.rs", repoName: "far" }, folderOf)).toBeNull();
    expect(treePathOf({ path: "a.rs" }, folderOf)).toBe("a.rs");
    // Its own row returns to the Diff showing it rather than opening the file viewer.
    expect(reopenedSelection({ path: "a.rs", repoName: "api" }, "api/a.rs", folderOf)).toBe("diff");
    expect(reopenedSelection({ path: "a.rs", external: true }, "a.rs", folderOf)).toBe("tree");
    expect(reopenedSelection({ path: "a.rs", repoName: "api" }, "a.rs", folderOf)).toBeNull();
  });

  it.each([
    [
      "inside its repo",
      { path: "src/a.rs", repoName: "api" },
      "api/src",
      "api/lib",
      { path: "lib/a.rs", repoName: "api", cited: true },
    ],
    [
      "out of its repo",
      { path: "src/a.rs", repoName: "api" },
      "api/src",
      "src",
      { path: "src/a.rs", repoName: undefined, external: true, cited: true },
    ],
    ["from the root", { path: "a.rs", external: true }, "a.rs", "b.rs", { path: "b.rs", external: true, cited: true }],
    [
      "another repo's file of that name",
      { path: "src/a.rs", repoName: "api" },
      "src",
      "lib",
      { path: "src/a.rs", repoName: "api" },
    ],
  ])("follows a move %s", (_case, file, from, to, expected) => {
    expect(movedSelection(file, from, to, folderOf)).toEqual(expected);
  });
});
