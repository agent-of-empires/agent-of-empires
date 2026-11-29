import { expect, it } from "vitest";
import { diffSelectionStale, selectedFileRevision } from "../diffSelection";
import type { RichDiffFile } from "../types";

const file = (path: string, repo_name?: string): RichDiffFile => ({
  path,
  old_path: null,
  status: "modified",
  additions: 0,
  deletions: 0,
  repo_name,
});

it("diffSelectionStale only for a loaded, uncited selection missing from the diff", () => {
  const cases: [string, Parameters<typeof diffSelectionStale>, boolean][] = [
    ["no selection", [null, false, [file("a.ts")]], false],
    ["cited", [{ path: "b.ts", cited: true }, false, [file("a.ts")]], false],
    ["loading", [{ path: "b.ts" }, true, []], false],
    ["absent", [{ path: "b.ts" }, false, [file("a.ts")]], true],
    ["present", [{ path: "a.ts", repoName: "api" }, false, [file("a.ts", "api")]], false],
    ["other repo", [{ path: "a.ts", repoName: "web" }, false, [file("a.ts", "api")]], true],
  ];
  for (const [name, args, expected] of cases) expect(diffSelectionStale(...args), name).toBe(expected);
});

it("selectedFileRevision follows only the selected file's entry", () => {
  const sel = { path: "a.ts" };
  const a = { ...file("a.ts"), additions: 2, deletions: 1, content_token: "5-1" };
  const base = selectedFileRevision(3, 9, sel, [a, file("b.ts")]);
  expect(base).toBe("3::modified:2:1:5-1:");

  expect(selectedFileRevision(3, 10, sel, [a, { ...file("b.ts"), additions: 9 }])).toBe(base);
  expect(selectedFileRevision(3, 9, sel, [{ ...a, additions: 3 }])).not.toBe(base);
  expect(selectedFileRevision(3, 9, sel, [{ ...a, status: "deleted" }])).not.toBe(base);
  expect(selectedFileRevision(3, 9, sel, [{ ...a, content_token: "5-2" }])).not.toBe(base);
  expect(selectedFileRevision(3, 9, sel, [{ ...a, base_token: "abc" }])).not.toBe(base);
  expect(selectedFileRevision(4, 9, sel, [a])).not.toBe(base);
  expect(selectedFileRevision(3, 9, sel, [{ ...a, old_path: "old.ts" }])).not.toBe(base);
});

it("selectedFileRevision never repeats a key while no entry matches", () => {
  const sel = { path: "a.ts" };
  const a = { ...file("a.ts"), content_token: "5-1" };
  // absent -> present -> absent again must not return the first absent key
  const absent1 = selectedFileRevision(3, 1, sel, []);
  const present = selectedFileRevision(3, 2, sel, [a]);
  const absent2 = selectedFileRevision(3, 3, sel, []);
  expect(new Set([absent1, present, absent2]).size).toBe(3);

  // A workspace default-repo citation has no repoName, so it never matches an entry that carries one.
  const unmatched = { path: "a.ts" };
  const withRepo = [{ ...a, repo_name: "api" }];
  const k1 = selectedFileRevision(3, 1, unmatched, withRepo);
  const k2 = selectedFileRevision(3, 2, unmatched, withRepo);
  expect(k2).not.toBe(k1);
  expect(selectedFileRevision(3, 1, unmatched, withRepo)).toBe(k1);
  expect(selectedFileRevision(3, 1, null, [a])).toBe("3:1");
});
