// A resume fires visibilitychange, pageshow and online together; only the first may redial.
export const RESUME_DIAL_GRACE_MS = 2000;
// A shorter hide leaves a socket intact, so replacing it would cost a resync and its pane claim.
export const RESUME_HIDDEN_MIN_MS = 5000;
// A timer that fires after this wall-clock gap means the page was suspended.
export const SUSPEND_GAP_MS = 5000;
export const LIVENESS_INTERVAL_MS = 1000;

/** Whether a page hidden at `hiddenAt` (0 while visible) stayed hidden long enough to be suspended. */
export function hiddenLongEnough(hiddenAt: number): boolean {
  return hiddenAt !== 0 && Date.now() - hiddenAt >= RESUME_HIDDEN_MIN_MS;
}

/** Register `handler` for every [target, type] pair and return a remover for all of them. */
export function listen(handler: EventListener, ...events: [EventTarget, string][]): () => void {
  for (const [target, type] of events) target.addEventListener(type, handler);
  return () => {
    for (const [target, type] of events) target.removeEventListener(type, handler);
  };
}
