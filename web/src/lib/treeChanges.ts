import { WRITE_RECEIPT_DEADLINE_MS } from "./api";
import { isWithin } from "./treePath";

const lastChange = new Map<string, Promise<unknown>>();
const running = new Map<string, Set<readonly string[]>>();

/**
 * A path of a Session's change still queued or running that one of `paths` is, lies in, or holds. Confirmed against
 * the tree as it was, a change there could act on what that change moved in or away.
 */
export function overlapping(sessionId: string, paths: readonly string[]): string | null {
  for (const other of running.get(sessionId) ?? [])
    for (const path of other) if (paths.some((mine) => isWithin(path, mine) || isWithin(mine, path))) return path;
  return null;
}

/**
 * Runs a Session's tree changes in turn, each from its request to its last callback, so App follows the open file
 * in the Daemon's order. One unanswered past the write deadline calls `overdue` and lets the next go, and still
 * lands when answered: it is not aborted, as the Daemon may still be doing it. Order still holds because a change
 * overlapping one not yet settled is refused (see `overlapping`).
 */
export function oneAtATime<T>(
  sessionId: string,
  paths: readonly string[],
  change: () => Promise<T>,
  overdue?: () => void,
): Promise<T> {
  const mine = running.get(sessionId) ?? new Set();
  running.set(sessionId, mine.add(paths));
  const before = lastChange.get(sessionId) ?? Promise.resolve();
  const run = before.then(change);
  void run
    .catch(() => {})
    .then(() => {
      mine.delete(paths);
      if (!mine.size && running.get(sessionId) === mine) running.delete(sessionId);
    });
  // Overdue from when it is sent, not from when it was queued.
  const turn = before.then(async () => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = await Promise.race([
      run.then(
        () => false,
        () => false,
      ),
      new Promise<boolean>((resolve) => (timer = setTimeout(() => resolve(true), WRITE_RECEIPT_DEADLINE_MS))),
    ]);
    clearTimeout(timer);
    if (late) overdue?.();
  });
  lastChange.set(sessionId, turn);
  void turn.then(() => lastChange.get(sessionId) === turn && lastChange.delete(sessionId));
  return run;
}
