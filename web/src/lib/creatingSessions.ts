import { useSyncExternalStore } from "react";
import type { CreateProgress, SessionResponse } from "./types";

/** Creates this tab sent whose Session is still being created. The wizard that sent one polls its
 *  progress until the request ends and records it here for the Session's view. In memory only. */
export interface CreatingSession {
  key: string;
  /** The create joined an image download already running. */
  waitingForUpdate: boolean;
  progress: CreateProgress | null;
}

const creating = new Map<string, CreatingSession>();
const listeners = new Set<() => void>();
const changed = () => listeners.forEach((listener) => listener());

export function noteCreatingSession(id: string, entry: CreatingSession): void {
  creating.set(id, entry);
  changed();
}

export function noteCreatingProgress(id: string, progress: CreateProgress): void {
  const entry = creating.get(id);
  if (!entry) return;
  creating.set(id, { ...entry, progress });
  changed();
}

export function creatingSession(id: string): CreatingSession | undefined {
  return creating.get(id);
}

export function forgetCreatingSession(id: string): void {
  if (creating.delete(id)) changed();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useCreatingSession(id: string): CreatingSession | undefined {
  return useSyncExternalStore(subscribe, () => creating.get(id));
}

/** How long a handoff waits for the list before opening without the row. */
export const OPEN_ONCE_LISTED_DEADLINE_MS = 3_000;

/** Opens a Session the wizard handed off by ID once a list read has its row, so the view stacks keep
 *  their kept views. Without the row, or once the read outlasts `deadlineMs`, it opens anyway, on the
 *  progress view inside the retained stack. */
export async function openOnceListed(
  id: string,
  {
    readList,
    inject,
    open,
  }: {
    /** Gives up, answering null, when `signal` aborts. */
    readList: (signal: AbortSignal) => Promise<{ sessions: SessionResponse[] } | null>;
    inject: (session: SessionResponse) => void;
    open: () => void;
  },
  deadlineMs = OPEN_ONCE_LISTED_DEADLINE_MS,
): Promise<void> {
  const row = (await readList(AbortSignal.timeout(deadlineMs)))?.sessions.find((session) => session.id === id);
  if (row) inject(row);
  open();
}
