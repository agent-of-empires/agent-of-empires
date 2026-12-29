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

it("selectedFileRevision follows only the selected file's entry", () => {
  const sel = { path: "a.ts" };
  const a = { ...file("a.ts"), additions: 2, deletions: 1, content_token: "5-1" };
  const base = selectedFileRevision(3, sel, [a, file("b.ts")]);
  expect(base).toBe("3::modified:5-1:");

  expect(selectedFileRevision(3, sel, [a, { ...file("b.ts"), additions: 9 }])).toBe(base);
  expect(selectedFileRevision(3, sel, [{ ...a, additions: 3, deletions: 4 }])).toBe(base);
  expect(selectedFileRevision(3, sel, [{ ...a, status: "deleted" }])).not.toBe(base);
  expect(selectedFileRevision(3, sel, [{ ...a, content_token: "5-2" }])).not.toBe(base);
  expect(selectedFileRevision(3, sel, [{ ...a, base_token: "abc" }])).not.toBe(base);
  expect(selectedFileRevision(4, sel, [a])).not.toBe(base);
  expect(selectedFileRevision(3, sel, [{ ...a, old_path: "old.ts" }])).not.toBe(base);
});

it("diffSelectionStale clears a plain pick that left the diff list, but keeps a kept one", () => {
  const files = [file("other.ts")];
  expect(diffSelectionStale({ path: "a.ts" }, false, files)).toBe(true);
  expect(diffSelectionStale({ path: "a.ts", kept: true }, false, files)).toBe(false);
});
