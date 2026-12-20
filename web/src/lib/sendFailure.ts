import { dismissSessionErrors } from "./errorLog";

/** `refused` is false when the message may still run. */
type Listener = (sessionId: string, refused: boolean) => void;

/** How many transcripts of each Session are in view: one says itself that a send failed. */
const open = new Map<string, number>();
const listeners = new Set<Listener>();

/** Counts a Session's transcript as in view until the returned function runs. */
export function openTranscript(sessionId: string): () => void {
  open.set(sessionId, (open.get(sessionId) ?? 0) + 1);
  dismissSessionErrors(sessionId);
  return () => {
    const left = (open.get(sessionId) ?? 0) - 1;
    if (left > 0) open.set(sessionId, left);
    else open.delete(sessionId);
  };
}

/** Says that a message to `sessionId` did not go through, unless a transcript of it is in view. */
export function reportSendFailure(sessionId: string, refused: boolean): void {
  if (open.has(sessionId)) return;
  for (const listener of listeners) listener(sessionId, refused);
}

export function onSendFailure(listener: Listener): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
