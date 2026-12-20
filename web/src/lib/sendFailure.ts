/** The Sessions open in this window: their transcript says itself that a send failed. */
const open = new Set<string>();
const listeners = new Set<(sessionId: string) => void>();

/** Counts a Session's transcript as open until the returned function runs. */
export function openTranscript(sessionId: string): () => void {
  open.add(sessionId);
  return () => void open.delete(sessionId);
}

/** Says that a message to `sessionId` could not be sent, unless its transcript is open. */
export function reportSendFailure(sessionId: string): void {
  if (open.has(sessionId)) return;
  for (const listener of listeners) listener(sessionId);
}

export function onSendFailure(listener: (sessionId: string) => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
