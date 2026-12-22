// A phone's return can fail a read before its network is back, while the Daemon answers in milliseconds.
// One retry after a pause tells that blip from a Daemon that is really gone.
export const READ_RETRY_PAUSE_MS = 2_000;

/** A read that fails this soon after a page return is the return's, not the Daemon's. */
export const RESUME_RETRY_WINDOW_MS = 10_000;

export const pauseMs = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** The first read's answer, or the second read's after the pause when the first failed. */
export async function readOnceMore<T>(read: () => Promise<T | null>): Promise<T | null> {
  const first = await read();
  return first !== null ? first : pauseMs(READ_RETRY_PAUSE_MS).then(read);
}
