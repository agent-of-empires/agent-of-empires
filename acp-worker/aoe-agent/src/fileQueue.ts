/**
 * Per-file serialization for tools that read-modify-write a path.
 *
 * `Edit` reads a whole file and writes it back, so two calls for one file that
 * interleave lose the earlier write. ACP guards each `fs/*` request, not the
 * read-modify-write between them. `Write` takes the same queue: a full write
 * landing between an `Edit`'s read and its write would be overwritten.
 */

import * as fs from "node:fs";
import * as path from "node:path";

/** One in-flight task per file, keyed by file identity. */
const fileLocks = new Map<string, Promise<unknown>>();

/**
 * The identity of the file a path names: the same inode when it exists (so
 * symlink, case and hard-link aliases share one queue), else the resolved
 * parent directory plus the basename.
 */
export function fileKey(file: string): string {
  const resolved = path.resolve(file);
  try {
    const stat = fs.statSync(resolved);
    if (stat.ino !== 0 || stat.dev !== 0) {
      return `inode:${stat.dev}:${stat.ino}`;
    }
  } catch {
    // A new file has no inode yet; use its directory identity below.
  }
  try {
    return `path:${path.join(fs.realpathSync(path.dirname(resolved)), path.basename(resolved))}`;
  } catch {
    return `path:${resolved}`;
  }
}

/** Stop a queued file operation whose turn is already cancelled. */
export function throwIfAborted(signal: AbortSignal): void {
  if (signal.aborted) throw new Error("the turn was cancelled");
}

/**
 * Run `task` after any earlier task for the same key has settled.
 */
export async function perFile<T>(key: string, task: () => Promise<T>): Promise<T> {
  const previous = fileLocks.get(key) ?? Promise.resolve();
  const current = previous.catch(() => undefined).then(task);
  fileLocks.set(key, current);
  try {
    return await current;
  } finally {
    if (fileLocks.get(key) === current) fileLocks.delete(key);
  }
}
