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

// Drafts storage refused (quota, storage disabled), kept for this page's life so minimizing doesn't lose them.
const unstored = new Map<string, string>();
// Bumped by every write and every opening of the sheet, so a discard's Undo can tell it is stale.
const versions = new Map<string, number>();
// Dismisses the Undo toast of the key's last discard, once that Undo no longer applies.
const undoDismissers = new Map<string, () => void>();

function bump(key: string): void {
  versions.set(key, (versions.get(key) ?? 0) + 1);
  const dismiss = undoDismissers.get(key);
  undoDismissers.delete(key);
  dismiss?.();
}

export function getComposeDraft(key: string): string {
  return unstored.get(key) ?? safeGetItem(key) ?? "";
}

/** Kept exactly as typed; text that is only whitespace removes the draft. Whether storage holds it. */
export function setComposeDraft(key: string, text: string): boolean {
  bump(key);
  let stored = true;
  if (text.trim()) stored = safeSetItem(key, text);
  else safeRemoveItem(key);
  if (stored) unstored.delete(key);
  else unstored.set(key, text);
  for (const cb of listeners) cb();
  return stored;
}

/** Marks the draft as opened in the sheet, so an Undo from before then no longer applies; whether storage holds it. */
export function openComposeDraft(key: string): { text: string; stored: boolean } {
  bump(key);
  return { text: getComposeDraft(key), stored: !unstored.has(key) };
}

/**
 * Clears the draft and offers an Undo through `offerUndo`, which returns the toast's dismiss. The Undo restores
 * `text` only while nothing has written the draft or opened it since; the first such write or opening dismisses it.
 */
export function discardComposeDraft(
  key: string,
  text: string,
  offerUndo: (undo: () => void) => (() => void) | undefined,
): void {
  setComposeDraft(key, "");
  const at = versions.get(key);
  const dismiss = offerUndo(() => {
    if (versions.get(key) === at && getComposeDraft(key) === "") setComposeDraft(key, text);
  });
  if (dismiss) undoDismissers.set(key, dismiss);
}

/** Whether `key` holds a draft, following writes from this tab and others. */
export function useComposeDraftSaved(key: string): boolean {
  return useSyncExternalStore(subscribe, () => getComposeDraft(key) !== "");
}

// `<session_id>:<surface>:<index>`, read from the right in case an id holds a colon.
function sessionOf(key: string): string {
  return key.slice(PREFIX.length).split(":").slice(0, -2).join(":");
}

/** Removes the drafts of Sessions not in `activeSessionIds`. */
export function sweepOrphanComposeDrafts(activeSessionIds: ReadonlySet<string>): void {
  const stale: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const key = window.localStorage.key(i);
      if (!key?.startsWith(PREFIX)) continue;
      if (!activeSessionIds.has(sessionOf(key))) stale.push(key);
    }
  } catch {
    // Storage unreadable: only the in-memory drafts below can be swept.
  }
  for (const key of unstored.keys()) {
    if (!activeSessionIds.has(sessionOf(key))) stale.push(key);
  }
  for (const key of stale) {
    safeRemoveItem(key);
    unstored.delete(key);
  }
  if (stale.length > 0) for (const cb of listeners) cb();
}
