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

/** When the Daemon answered each of a Session's changes, in which order, and the paths it touched. */
const answered = new Map<string, { paths: readonly string[]; at: number; seq: number }[]>();
let answers = 0;

/** How many changes the Daemon has answered so far: a pick records it to know what was answered after. */
export function answeredSoFar(): number {
  return answers;
}

/** Whether a change on `path` or a folder holding it was answered after `seen` answers. */
export function changedSince(sessionId: string, path: string, seen: number): boolean {
  return (answered.get(sessionId) ?? []).some(
    (change) => change.seq > seen && change.paths.some((other) => isWithin(other, path)),
  );
}

/**
 * When the Daemon answered changes on `path` or a folder holding it: a listing of its folder from before may show what
 * they moved away or replaced. A change below it leaves its own entry as it was.
 */
export function changedAt(sessionId: string, path: string): number[] {
  return (answered.get(sessionId) ?? [])
    .filter((change) => change.paths.some((other) => isWithin(other, path)))
    .map((change) => change.at);
}

/**
 * Runs a Session's tree changes in turn, each from its request to the end of `apply`, so App follows the open file
 * in the Daemon's order. A request unanswered past the write deadline calls `overdue` and lets the next change go,
 * and still lands when answered: it is not aborted, as the Daemon may still be doing it. Order still holds because a
 * change overlapping one not yet settled is refused (see `overlapping`).
 */
export function oneAtATime<R>(
  sessionId: string,
  paths: readonly string[],
  request: () => Promise<R>,
  apply: (result: R) => Promise<void> | void,
  overdue?: () => void,
): Promise<void> {
  const mine = running.get(sessionId) ?? new Set();
  running.set(sessionId, mine.add(paths));
  const before = lastChange.get(sessionId) ?? Promise.resolve();
  const answer = before.then(request);
  const run = answer.then((result) => {
    answered.set(sessionId, [...(answered.get(sessionId) ?? []), { paths, at: Date.now(), seq: ++answers }]);
    return apply(result);
  });
  void run
    .catch(() => {})
    .then(() => {
      mine.delete(paths);
      if (!mine.size && running.get(sessionId) === mine) running.delete(sessionId);
    });
  // Overdue from when it is sent, not from when it was queued.
  const turn = before.then(async () => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = new Promise<"late">(
      (resolve) => (timer = setTimeout(() => resolve("late"), WRITE_RECEIPT_DEADLINE_MS)),
    );
    const settled = () => "settled" as const;
    if ((await Promise.race([answer.then(settled, settled), deadline])) === "late") overdue?.();
    await Promise.race([run.then(settled, settled), deadline]);
    clearTimeout(timer);
  });
  lastChange.set(sessionId, turn);
  void turn.then(() => lastChange.get(sessionId) === turn && lastChange.delete(sessionId));
  return run;
}
