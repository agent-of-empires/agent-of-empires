// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";

import { useDiffFiles } from "./useDiffFiles";
import { useFileContents, __resetFileContentsCache } from "./useFileContents";
import { selectedFileRevision } from "../lib/diffSelection";
import type { RichDiffFile, RichFileContentsResponse } from "../lib/types";

vi.mock("../lib/api", () => ({
  getSessionDiffFiles: vi.fn(),
  getSessionFileContents: vi.fn(),
  reportTelemetrySeen: vi.fn(),
}));

import { getSessionDiffFiles, getSessionFileContents } from "../lib/api";

const mockFiles = vi.mocked(getSessionDiffFiles);
const mockContents = vi.mocked(getSessionFileContents);

const entry = (path: string, additions: number, token: string): RichDiffFile => ({
  path,
  old_path: null,
  status: "modified",
  additions,
  deletions: 0,
  content_token: token,
});

beforeEach(() => {
  __resetFileContentsCache();
  mockFiles.mockReset();
  mockContents.mockReset();
});

it("polls where only another file changes neither refetch nor remount the open file", async () => {
  const b = entry("b.ts", 1, "1-1");
  const body = (path: string): RichFileContentsResponse => ({
    file: { path, old_path: null, status: "modified", additions: 1, deletions: 0 },
    old_content: "",
    new_content: "x",
    patch: "",
    is_binary: false,
    truncated: false,
  });
  mockContents.mockImplementation(async (_s, path) => body(path));
  let releaseList: (v: Awaited<ReturnType<typeof getSessionDiffFiles>>) => void = () => {};
  mockFiles.mockImplementationOnce(() => new Promise((r) => (releaseList = r)));

  const { result } = renderHook(() => {
    const diff = useDiffFiles("s1", true);
    const fileRevision = selectedFileRevision(diff.revision, diff.filesRevision, { path: "b.ts" }, diff.files);
    useFileContents("s1", "b.ts", undefined, fileRevision);
    return { diff, fileRevision };
  });
  // The initial content request must start before the list lands, or the new key cancels its timer.
  await waitFor(() => expect(mockContents).toHaveBeenCalledTimes(1));
  await act(async () => {
    releaseList({
      files: [entry("a.ts", 1, "1-1"), b],
      per_repo_bases: [{ base_branch: "main", repo_path: "" }],
      warning: null,
    });
  });
  // Once without the list, once keyed by b.ts's own entry.
  await waitFor(() => expect(result.current.diff.files).toHaveLength(2));
  await waitFor(() => expect(mockContents).toHaveBeenCalledTimes(2));
  const revisionBefore = result.current.diff.revision;
  const keyBefore = result.current.fileRevision;

  for (let n = 2; n <= 7; n++) {
    mockFiles.mockResolvedValueOnce({
      files: [entry("a.ts", n, `${n}-${n}`), b],
      per_repo_bases: [{ base_branch: "main", repo_path: "" }],
      warning: null,
    });
    await act(() => result.current.diff.refresh());
  }

  expect(result.current.diff.files[0]!.additions).toBe(7);
  expect(result.current.diff.revision).toBe(revisionBefore);
  expect(result.current.fileRevision).toBe(keyBefore);
  // An unchanged key never re-arms the fetch effect, so no later fetch can be pending.
  expect(mockContents).toHaveBeenCalledTimes(2);
});
