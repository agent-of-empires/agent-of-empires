import type { SessionResponse } from "../../lib/types";
import { isWithin } from "../../lib/treePath";

/** The open file as App holds it: a Diff pick in a Workspace names its repo, and its path is relative to it. */
interface Selection {
  path: string;
  repoName?: string;
  kept?: boolean;
  external?: boolean;
}

/** Where a Workspace repo sits in the Files tree, which lists the session root; null outside it. */
export function repoFolder(
  session: Pick<SessionResponse, "project_path" | "workspace_repos"> | undefined,
  repoName: string,
): string | null {
  const root = session?.project_path.replace(/\/+$/, "");
  const checkout = session?.workspace_repos.find((repo) => repo.name === repoName)?.worktree_path.replace(/\/+$/, "");
  return root && checkout?.startsWith(`${root}/`) ? checkout.slice(root.length + 1) : null;
}

/** The selection's path in the Files tree, or null for a repo the tree does not hold. */
export function treePathOf(file: Selection, folderOf: (repoName: string) => string | null): string | null {
  if (!file.repoName) return file.path;
  const folder = folderOf(file.repoName);
  return folder === null ? null : `${folder}/${file.path}`;
}

/**
 * The selection once the tree moved `from` to `to`. Kept, so a Diff pick is not closed for missing from a
 * diff list that has not caught up; a file moved out of its repo opens from the session root.
 */
export function movedSelection<T extends Selection>(
  file: T,
  from: string,
  to: string,
  folderOf: (repoName: string) => string | null,
): T {
  const path = treePathOf(file, folderOf);
  if (path === null || !isWithin(from, path)) return file;
  const next = to + path.slice(from.length);
  if (!file.repoName) return followUp({ ...file, path: next, kept: true });
  const folder = folderOf(file.repoName);
  if (folder !== null && next.startsWith(`${folder}/`))
    return followUp({ ...file, path: next.slice(folder.length + 1), kept: true });
  return followUp({ ...file, path: next, repoName: undefined, external: true, kept: true });
}

const followUps = new WeakSet<object>();

/** Marks a selection App made to follow the tree, which the person did not open. */
export function followUp<T extends object>(file: T): T {
  followUps.add(file);
  return file;
}

/** What the main area shows: the open file, whether its tab or the Agent's is in front, and a phone's view. */
export interface Shown {
  file: object | null;
  fileShown: boolean;
  view: string;
}

/** Whether the main area changed by the person's doing, not by the tree following a move or closing what it deleted. */
export function navigated(was: Shown, now: Shown, closedByTree: boolean): boolean {
  const byTree = now.file === null ? closedByTree : followUps.has(now.file);
  return (
    (was.file !== now.file && !byTree) ||
    (was.fileShown !== now.fileShown && !(now.file === null && closedByTree)) ||
    was.view !== now.view
  );
}

/** The tree path a file viewer resolved an opening to, once its read landed. */
export interface ResolvedTreePath {
  /** The selection the read was for; another opening of the same path must read it again. */
  opening: object;
  tree: string | null;
}

/** `seen`'s tree path when it is about this very opening: only the file viewer, for external files, reports one. */
export function resolvedTreePath(file: Selection, seen: ResolvedTreePath | null) {
  return file.external && seen?.opening === file ? seen.tree : null;
}

/** Whether deleting tree entry `entry` removes the selection: its own path, or the tree path it resolved to. */
export function deletedBy(
  file: Selection,
  entry: string,
  folderOf: (repoName: string) => string | null,
  resolved: string | null,
): boolean {
  const path = treePathOf(file, folderOf);
  return (path !== null && isWithin(entry, path)) || (resolved !== null && isWithin(entry, resolved));
}

/** Whether moving `from` leaves the selection behind: the tree path it resolved to moves, but its own path stays. */
export function movedAway(
  file: Selection,
  from: string,
  folderOf: (repoName: string) => string | null,
  resolved: string | null,
): boolean {
  const path = treePathOf(file, folderOf);
  return resolved !== null && isWithin(from, resolved) && !(path !== null && isWithin(from, path));
}

/**
 * Whether opening tree row `path` returns to the open file instead: "tree" for a file the viewer shows, "diff"
 * for a Diff pick, which stays in Diff; null for another file.
 */
export function reopenedSelection(
  file: Selection | null,
  path: string,
  folderOf: (repoName: string) => string | null,
): "tree" | "diff" | null {
  if (!file || treePathOf(file, folderOf) !== path) return null;
  return file.external ? "tree" : "diff";
}

/**
 * Lets the newest late New File that succeeded open, once no newer one is pending, if nothing was opened since it
 * started and `still()` holds. Creates settle one at a time, so an older one waits for the newer to land or fail.
 */
export function openingGate() {
  let openings = 0;
  let tickets = 0;
  const pending = new Set<number>();
  let held: { ticket: number; path: string; at: number; still: () => boolean; open: (path: string) => void } | null =
    null;
  return {
    opened: () => void (openings += 1),
    /** Its result takes the created path, or null for one that failed or opens nothing. */
    defer(still: () => boolean, open: (path: string) => void) {
      const at = openings;
      const ticket = ++tickets;
      pending.add(ticket);
      return (path: string | null) => {
        pending.delete(ticket);
        if (path !== null && (held === null || ticket > held.ticket)) held = { ticket, path, at, still, open };
        if ([...pending].some((other) => other > (held?.ticket ?? ticket))) return;
        const chosen = held;
        held = null;
        if (chosen && openings === chosen.at && chosen.still()) chosen.open(chosen.path);
      };
    },
  };
}
