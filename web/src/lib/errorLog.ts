import { useSyncExternalStore } from "react";
import { onServerDownChange } from "./connectionState";

export interface ErrorAction {
  label: string;
  /** Returning false keeps the error for another try. */
  run: () => boolean | void;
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
}

// A dead Daemon is noticed by the next poll, which can take its whole deadline.
const DISCONNECT_NOTICE_MS = 20_000;

// A failing poll can name a new path each time, so nothing else bounds the list.
const MAX_ERRORS = 50;

let log: ErrorLog = { errors: [], line: false, open: false, announced: null };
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
  const errors = [error, ...log.errors.filter((e) => e !== same)].slice(0, MAX_ERRORS);
  update({ errors, line: true, announced: error });
}

export const dismissError = (id: number) => update({ errors: log.errors.filter((e) => e.id !== id) });
export const clearErrors = () => update({ errors: [] });
export const setErrorsOpen = (open: boolean) => update({ open });
/** Leaves only the header's number. */
export const shrinkErrors = () => update({ line: false, open: false });

// The Disconnected bar says it for every request that failed on the way to it.
onServerDownChange((down) => {
  if (!down) return;
  const since = Date.now() - DISCONNECT_NOTICE_MS;
  update({ errors: log.errors.filter((e) => e.at < since || !e.message.startsWith("Network error")) });
});

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => void listeners.delete(listener);
};

export const useErrorLog = () => useSyncExternalStore(subscribe, () => log);
