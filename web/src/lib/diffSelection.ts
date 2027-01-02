import type { RichDiffFile } from "./types";

/** Re-fetch key for a viewer: the numeric list revision, or the composite key from `selectedFileRevision`. */
export type FileRevision = number | string;

type Pick = { path: string; repoName?: string; cited?: boolean; kept?: boolean };

const listed = (pick: Pick, diffFiles: RichDiffFile[]) =>
  diffFiles.some((f) => f.path === pick.path && (f.repo_name ?? undefined) === (pick.repoName ?? undefined));

/** A plain diff-list pick whose path and repo left the diff files. Transcript links and kept selections are exempt. */
export function diffSelectionStale(selectedFile: Pick | null, diffFilesLoading: boolean, diffFiles: RichDiffFile[]) {
  if (!selectedFile || selectedFile.cited || selectedFile.kept || diffFilesLoading) return false;
  return !listed(selectedFile, diffFiles);
}

/** A pick kept through a tree move, once the diff list shows it at its new path: from then on it is a plain pick. */
export function keptSelectionListed(selectedFile: Pick | null, diffFilesLoading: boolean, diffFiles: RichDiffFile[]) {
  return !!selectedFile?.kept && !diffFilesLoading && listed(selectedFile, diffFiles);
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
  return `${revision}:${entry.old_path ?? ""}:${entry.status}:${entry.content_token ?? ""}:${entry.base_token ?? ""}`;
}
