/** Puts a failed send in the error bar and returns what takes it out again. `refused` is false when it may still run. */
type Listener = (sessionId: string, refused: boolean) => () => void;

/** The Sessions whose transcript is in view: it says itself that a send failed. */
const open = new Set<string>();
const shown = new Map<string, Array<() => void>>();
const listeners = new Set<Listener>();

/** Counts a Session's transcript as in view until the returned function runs. */
export function openTranscript(sessionId: string): () => void {
  open.add(sessionId);
  for (const dismiss of shown.get(sessionId) ?? []) dismiss();
  shown.delete(sessionId);
  return () => void open.delete(sessionId);
}

/** Says that a message to `sessionId` did not go through, unless its transcript is in view. */
export function reportSendFailure(sessionId: string, refused: boolean): void {
  if (open.has(sessionId)) return;
  const added = Array.from(listeners, (listener) => listener(sessionId, refused));
  shown.set(sessionId, [...(shown.get(sessionId) ?? []), ...added]);
}

export function onSendFailure(listener: Listener): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
