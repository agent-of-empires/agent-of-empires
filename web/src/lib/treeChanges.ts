import { WRITE_RECEIPT_DEADLINE_MS } from "./api";

const lastChange = new Map<string, Promise<unknown>>();

/**
 * Runs a Session's tree changes in turn, each from its request to its last callback, so App follows the open file
 * in the Daemon's order. One unanswered past the write deadline lets the next go and still lands when answered:
 * the Daemon holds its write lock until it is done, so it still answers them in order.
 */
export function oneAtATime<T>(sessionId: string, change: () => Promise<T>): Promise<T> {
  const before = lastChange.get(sessionId) ?? Promise.resolve();
  const run = before.then(change);
  // Overdue from when it is sent, not from when it was queued.
  const turn = before.then(() =>
    Promise.race([run.catch(() => {}), new Promise((resolve) => setTimeout(resolve, WRITE_RECEIPT_DEADLINE_MS))]),
  );
  lastChange.set(sessionId, turn);
  void turn.then(() => lastChange.get(sessionId) === turn && lastChange.delete(sessionId));
  return run;
}
