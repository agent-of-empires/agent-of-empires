// Compose drafts, one per Session terminal, in localStorage: per-browser view state, so a draft survives a Session
// switch or a reload on this device. `useOrphanSweep` removes a deleted Session's drafts.

import { useSyncExternalStore } from "react";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

const PREFIX = "terminal:compose-draft:";

export function composeDraftKey(sessionId: string, surface: string, terminalIndex: number): string {
  return `${PREFIX}${sessionId}:${surface}:${terminalIndex}`;
}

const listeners = new Set<() => void>();

function subscribe(cb: () => void): () => void {
  listeners.add(cb);
  // Another tab's write arrives as a storage event.
  window.addEventListener("storage", cb);
  return () => {
    listeners.delete(cb);
    window.removeEventListener("storage", cb);
  };
}

export function getComposeDraft(key: string): string {
  return safeGetItem(key) ?? "";
}

/** Kept exactly as typed; text that is only whitespace removes the draft. */
export function setComposeDraft(key: string, text: string): void {
  if (text.trim()) safeSetItem(key, text);
  else safeRemoveItem(key);
  for (const cb of listeners) cb();
}

/** Whether `key` holds a draft, following writes from this tab and others. */
export function useComposeDraftSaved(key: string): boolean {
  return useSyncExternalStore(subscribe, () => getComposeDraft(key) !== "");
}

/** Removes the drafts of Sessions not in `activeSessionIds`. */
export function sweepOrphanComposeDrafts(activeSessionIds: ReadonlySet<string>): void {
  const stale: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const key = window.localStorage.key(i);
      if (!key?.startsWith(PREFIX)) continue;
      // `<session_id>:<surface>:<index>`, read from the right in case an id holds a colon.
      const sessionId = key.slice(PREFIX.length).split(":").slice(0, -2).join(":");
      if (!activeSessionIds.has(sessionId)) stale.push(key);
    }
  } catch {
    return;
  }
  for (const key of stale) safeRemoveItem(key);
  if (stale.length > 0) for (const cb of listeners) cb();
}
