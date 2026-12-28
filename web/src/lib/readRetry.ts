// A phone's return can fail a read before its network is back, while the Daemon answers in milliseconds.
// One retry after a pause tells that blip from a Daemon that is really gone.
export const READ_RETRY_PAUSE_MS = 2_000;

/** A read that fails this soon after a page return is the return's, not the Daemon's. */
export const RESUME_RETRY_WINDOW_MS = 10_000;

const sentOnce = new WeakSet<RequestInit>();

/** Fetch options for a read that a write waits on: what the write was allowed on may change before a second try. */
export function sendOnce(): RequestInit {
  const init = {};
  sentOnce.add(init);
  return init;
}

export const isSentOnce = (init?: RequestInit) => init !== undefined && sentOnce.has(init);

/** Aborting `signal` ends the pause at once, as it ends a fetch. */
export const pauseMs = (ms: number, signal?: AbortSignal | null) =>
  new Promise<void>((resolve, reject) => {
    signal?.throwIfAborted();
    const abort = () => {
      clearTimeout(timer);
      reject(signal!.reason);
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", abort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", abort, { once: true });
  });

/** The first read's answer, or the second read's after the pause when the first failed. */
export async function readOnceMore<T>(read: () => Promise<T | null>): Promise<T | null> {
  const first = await read();
  return first !== null ? first : pauseMs(READ_RETRY_PAUSE_MS).then(read);
}
