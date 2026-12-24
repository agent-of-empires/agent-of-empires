// Whether the backend is reachable, driven by the `/api/sessions` poller; lets the fetch interceptor suppress toast floods.

import { useSyncExternalStore } from "react";

let serverDown = false;
const listeners = new Set<(down: boolean) => void>();

/** An auth lockout reported by the Daemon (429 `rate_limited`). */
export interface AuthLockout {
  message: string;
  retryAfterSecs: number | null;
}

const authRejectedSignals = new WeakSet<AbortSignal>();
let authLockout: AuthLockout | null = null;
let authLockoutTimer: ReturnType<typeof setTimeout> | undefined;
const authLockoutListeners = new Set<() => void>();

/** Marks that an API response failed authentication or auth rate limiting rather than connectivity. */
export function noteAuthRejection(signal?: AbortSignal | null): void {
  if (signal) authRejectedSignals.add(signal);
}

export function wasAuthRejected(signal?: AbortSignal | null): boolean {
  return signal ? authRejectedSignals.has(signal) : false;
}

export function setAuthLockout(next: AuthLockout | null): void {
  if (authLockoutTimer !== undefined) {
    clearTimeout(authLockoutTimer);
    authLockoutTimer = undefined;
  }
  const same =
    authLockout === next ||
    (authLockout !== null &&
      next !== null &&
      authLockout.message === next.message &&
      authLockout.retryAfterSecs === next.retryAfterSecs);
  authLockout = next;
  if (next !== null && next.retryAfterSecs !== null) {
    const lockout = next;
    const delay = next.retryAfterSecs * 1000;
    authLockoutTimer = setTimeout(() => {
      authLockoutTimer = undefined;
      if (authLockout !== lockout) return;
      authLockout = null;
      for (const fn of authLockoutListeners) fn();
    }, delay);
  }
  if (!same) for (const fn of authLockoutListeners) fn();
}

const subscribeAuthLockout = (onChange: () => void) => {
  authLockoutListeners.add(onChange);
  return () => void authLockoutListeners.delete(onChange);
};

const authLockoutSnapshot = () => authLockout;

export function useAuthLockout(): AuthLockout | null {
  return useSyncExternalStore(subscribeAuthLockout, authLockoutSnapshot, authLockoutSnapshot);
}

export function setServerDown(down: boolean): void {
  if (serverDown === down) return;
  serverDown = down;
  for (const fn of listeners) fn(down);
  if (!down) noteDaemonChanged(false);
}

const changeListeners = new Set<(restarted: boolean) => void>();

/** The Daemon may have changed under the page: it reconnected, or a read reached a new Daemon epoch. A restart
 *  between two polls shows only as the epoch, so callers that re-read server settings listen here. `restarted` is
 *  false for a mere reconnect; if the Daemon did restart, its new epoch follows as a second call. */
export function onDaemonChanged(fn: (restarted: boolean) => void): () => void {
  changeListeners.add(fn);
  return () => changeListeners.delete(fn);
}

export function noteDaemonChanged(restarted = true): void {
  for (const fn of changeListeners) fn(restarted);
}

export function isServerDown(): boolean {
  return serverDown;
}

export function onServerDownChange(fn: (down: boolean) => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

const subscribeServerDown = (onChange: () => void) => onServerDownChange(onChange);

/** Lets controls that need the API disable themselves without prop drilling. */
export function useServerDown(): boolean {
  return useSyncExternalStore(subscribeServerDown, isServerDown, isServerDown);
}

export const OFFLINE_TITLE = "Disconnected — reconnect to use";
