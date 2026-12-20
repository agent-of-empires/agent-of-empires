import { dismissSessionErrors } from "./errorLog";

/** `refused` is false when the message may still run. */
type Listener = (sessionId: string, refused: boolean) => void;

/** The Sessions whose transcript is in view: it says itself that a send failed. */
const open = new Set<string>();
const listeners = new Set<Listener>();

/** Counts a Session's transcript as in view until the returned function runs. */
export function openTranscript(sessionId: string): () => void {
  open.add(sessionId);
  dismissSessionErrors(sessionId);
  return () => void open.delete(sessionId);
}

/** Says that a message to `sessionId` did not go through, unless its transcript is in view. */
export function reportSendFailure(sessionId: string, refused: boolean): void {
  if (open.has(sessionId)) return;
  for (const listener of listeners) listener(sessionId, refused);
}

export function onSendFailure(listener: Listener): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
