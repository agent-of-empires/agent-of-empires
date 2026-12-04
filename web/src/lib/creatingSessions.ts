/** Creates this tab sent whose Session is still being created, so its view can poll the create's
 *  progress by idempotency key. In memory only: another tab or a reload shows a plain starting state. */
export interface CreatingSession {
  key: string;
  /** The create joined an image download already running. */
  waitingForUpdate: boolean;
}

const creating = new Map<string, CreatingSession>();

export function noteCreatingSession(id: string, entry: CreatingSession): void {
  creating.set(id, entry);
}

export function creatingSession(id: string): CreatingSession | undefined {
  return creating.get(id);
}

export function forgetCreatingSession(id: string): void {
  creating.delete(id);
}
