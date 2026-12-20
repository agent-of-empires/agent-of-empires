import { useSyncExternalStore } from "react";
import { onServerDownChange } from "./connectionState";

export interface ErrorAction {
  label: string;
  /** Returning false keeps the error for another try. */
  run: () => boolean | void;
  /** The Session it opens. While that one is open, behind a file or the terminal, there is nowhere to go. */
  sessionId?: string;
}

export interface AppError {
  id: number;
  message: string;
  at: number;
  /** How often it happened. */
  count: number;
  action?: ErrorAction;
}

interface ErrorLog {
  /** Newest first, until closed or the page reloads. */
  errors: readonly AppError[];
  /** The line under the header is due; without it only the header's number is left. */
  line: boolean;
  /** The list is open. */
  open: boolean;
  /** What a screen reader was last told. Closing an error must not read out the one behind it. */
  announced: AppError | null;
  /** The Session this window has open. */
  sessionId: string | null;
}

// A dead Daemon is noticed by the next poll, which can take its whole deadline.
const DISCONNECT_NOTICE_MS = 20_000;

// A failing poll can name a new path each time, so nothing else bounds the list. An error with an action stays past
// it: Reopen can be the only way back to a failed launch.
const MAX_ERRORS = 50;

let log: ErrorLog = { errors: [], line: false, open: false, announced: null, sessionId: null };
let nextId = 1;
const listeners = new Set<() => void>();

function update(next: Partial<ErrorLog>) {
  log = { ...log, ...next };
  if (log.errors.length === 0) log = { ...log, line: false, open: false };
  for (const listener of listeners) listener();
}

export function addError(message: string, action?: ErrorAction): void {
  // Two errors with an action each lead somewhere of their own, so they never merge.
  const same = action ? undefined : log.errors.find((e) => e.message === message && !e.action);
  const error = { id: same?.id ?? nextId++, message, at: Date.now(), count: (same?.count ?? 0) + 1, action };
  const rest = log.errors.filter((e) => e !== same);
  const errors = [error, ...rest].filter((e, i) => i < MAX_ERRORS || e.action);
  update({ errors, line: true, announced: error });
}

/** The line goes with its error: the next one had its time. */
function dismissWhere(gone: (error: AppError) => boolean) {
  if (!log.errors.some(gone)) return;
  update({ errors: log.errors.filter((e) => !gone(e)), line: log.line && !gone(log.errors[0]!) });
}

export const dismissError = (id: number) => dismissWhere((e) => e.id === id);
export const dismissSessionErrors = (sessionId: string) => dismissWhere((e) => e.action?.sessionId === sessionId);
export const clearErrors = () => update({ errors: [] });
export const setErrorsOpen = (open: boolean) => update({ open });
export const setErrorsSession = (sessionId: string | null) => update({ sessionId });
/** Leaves only the header's number. */
export const shrinkErrors = () => update({ line: false, open: false });

// The Disconnected bar says it for every request that failed on the way to it.
onServerDownChange((down) => {
  if (!down) return;
  const since = Date.now() - DISCONNECT_NOTICE_MS;
  update({
    errors: log.errors.filter((e) => e.action || e.at < since || !e.message.startsWith("Network error")),
    // What is left is old by the time the bar goes.
    line: false,
  });
});

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => void listeners.delete(listener);
};

export const useErrorLog = () => useSyncExternalStore(subscribe, () => log);
