import { describe, expect, it } from "vitest";
import {
  deletedBy,
  movedAway,
  followUp,
  movedSelection,
  navigated,
  openingGate,
  reopenedSelection,
  repoFolder,
  resolvedTreePath,
  treePathOf,
} from "./treeSelection";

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
      { path: "lib/a.rs", repoName: "api", kept: true },
    ],
    [
      "out of its repo",
      { path: "src/a.rs", repoName: "api" },
      "api/src",
      "src",
      { path: "src/a.rs", repoName: undefined, external: true, kept: true },
    ],
    ["from the root", { path: "a.rs", external: true }, "a.rs", "b.rs", { path: "b.rs", external: true, kept: true }],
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

  // A file opened through `link`, which points at `src`, resolves to the tree path `src/a.rs`.
  it.each([
    ["the link", "link", true],
    ["its target", "src", true],
    ["another folder", "lib", false],
  ])("closes a file opened through a link when %s is deleted, and only then", (_, entry, closed) => {
    expect(deletedBy({ path: "link/a.rs", external: true }, entry, folderOf, "src/a.rs")).toBe(closed);
  });

  it("uses a viewer's resolved tree path only for the opening it read", () => {
    const opened = { path: "link.txt", external: true };
    const seen = { opening: opened, tree: "real.txt" };
    expect(resolvedTreePath(opened, seen)).toBe("real.txt");
    // The same alias opened again, after its target may have changed, must be read again.
    expect(resolvedTreePath({ path: "link.txt", external: true }, seen)).toBeNull();
    // A Diff pick is not a viewer's file.
    const pick = { path: "link.txt" };
    expect(resolvedTreePath(pick, { opening: pick, tree: "real.txt" })).toBeNull();
  });

  it.each([
    ["its target", "src", "src2", true],
    ["the link itself", "link", "link2", false],
    ["another folder", "lib", "lib2", false],
  ])("closes a file opened through a link when %s moves away", (_, from, to, closed) => {
    expect(movedAway({ path: "link/a.rs", external: true }, from, folderOf, "src/a.rs")).toBe(closed);
  });

  it("opens the newest late New File that succeeded, once no newer one is pending, and only with nothing opened since", () => {
    const opened: string[] = [];
    const open = (path: string) => opened.push(path);
    const gate = openingGate();
    gate.defer(() => true, open)("plain.rs");
    // In turn, as the queue settles them: the older one waits for the newer.
    const older = gate.defer(() => true, open);
    const newer = gate.defer(() => true, open);
    older("older.rs");
    newer("newer.rs");
    const kept = gate.defer(() => true, open);
    const failed = gate.defer(() => true, open);
    kept("kept.rs");
    failed(null);
    const beforeTab = gate.defer(() => true, open);
    gate.opened();
    beforeTab("tab.rs");
    gate.defer(() => false, open)("other-session.rs");
    expect(opened).toEqual(["plain.rs", "newer.rs", "kept.rs"]);
  });

  it("counts what the person opened or showed, not the tree following a move or closing a deleted file", () => {
    const file = { path: "a.rs" };
    const was = { file, fileShown: true, view: "files" };
    const moved = movedSelection(file, "a.rs", "b.rs", folderOf);
    expect(navigated(was, { ...was, file: moved }, false)).toBe(false);
    expect(navigated(was, { ...was, file: followUp({ ...file, kept: false }) }, false)).toBe(false);
    expect(navigated(was, { ...was, file: null, fileShown: false }, true)).toBe(false);
    // Closed, opened, a tab or a phone view picked by the person, also on a file the tree moved.
    expect(navigated(was, { ...was, file: null, fileShown: false }, false)).toBe(true);
    expect(navigated(was, { ...was, file: { path: "c.rs" } }, false)).toBe(true);
    expect(navigated({ ...was, file: moved }, { ...was, file: moved, fileShown: false }, false)).toBe(true);
    expect(navigated(was, { ...was, view: "diff" }, false)).toBe(true);
  });
});
