/**
 * Serialization for tools that read-modify-write a file.
 *
 * `Edit` reads a whole file and writes it back, so two mutations that
 * interleave can lose the earlier write. Per-path keys cannot cover mapped
 * sandbox paths (two spellings resolving to one host file) or a path whose
 * identity changes when a write creates it, so `Write` and `Edit` share one
 * queue instead.
 */

/** The tail of the mutation queue; each task waits for the previous one. */
let tail: Promise<unknown> = Promise.resolve();

/** Run `task` after every earlier mutation has settled. */
export async function serializeMutation<T>(task: () => Promise<T>): Promise<T> {
  const current = tail.then(task);
  tail = current.catch(() => undefined);
  return current;
}

/** Stop a queued file operation whose turn is already cancelled. */
export function throwIfAborted(signal: AbortSignal): void {
  if (signal.aborted) throw new Error("the turn was cancelled");
}
