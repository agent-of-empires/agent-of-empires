import type { RichDiffFile } from "./types";

/** A plain diff-list pick whose path and repo left the diff files. Selections opened from transcript links are exempt. */
export function diffSelectionStale(
  selectedFile: { path: string; repoName?: string; cited?: boolean } | null,
  diffFilesLoading: boolean,
  diffFiles: RichDiffFile[],
): boolean {
  if (!selectedFile || selectedFile.cited || diffFilesLoading) return false;
  return !diffFiles.some(
    (f) => f.path === selectedFile.path && (f.repo_name ?? undefined) === (selectedFile.repoName ?? undefined),
  );
}

/** Re-fetch key for the open file: the list revision plus that file's own entry, so another file's change does not refetch it. Without a matching entry, any list change refetches. */
export function selectedFileRevision(
  revision: number,
  filesRevision: number,
  selectedFile: { path: string; repoName?: string } | null,
  diffFiles: RichDiffFile[],
): string {
  const entry =
    selectedFile &&
    diffFiles.find(
      (f) => f.path === selectedFile.path && (f.repo_name ?? undefined) === (selectedFile.repoName ?? undefined),
    );
  if (!entry) return `${revision}:${filesRevision}`;
  return `${revision}:${entry.old_path ?? ""}:${entry.status}:${entry.additions}:${entry.deletions}:${entry.content_token ?? ""}:${entry.base_token ?? ""}`;
}
