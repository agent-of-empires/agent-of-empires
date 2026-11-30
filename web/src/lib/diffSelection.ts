import type { RichDiffFile } from "./types";

/** Re-fetch key for a viewer: the numeric list revision, or the composite key from `selectedFileRevision`. */
export type FileRevision = number | string;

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

/** Re-fetch key for the open file: the list revision plus that file's own entry, so another file's change does not refetch it. A selection without a repoName resolves to `defaultRepo`, the first workspace member, as the Daemon does. Without a matching entry, only the list revision applies. */
export function selectedFileRevision(
  revision: number,
  selectedFile: { path: string; repoName?: string } | null,
  diffFiles: RichDiffFile[],
  defaultRepo?: string,
): string {
  const repo = selectedFile?.repoName ?? defaultRepo;
  const entry = selectedFile && diffFiles.find((f) => f.path === selectedFile.path && f.repo_name === repo);
  if (!entry) return `${revision}`;
  return `${revision}:${entry.old_path ?? ""}:${entry.status}:${entry.additions}:${entry.deletions}:${entry.content_token ?? ""}:${entry.base_token ?? ""}`;
}
