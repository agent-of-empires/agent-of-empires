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

// Every stored draft write also stores a fresh `<id> <key>` here. Storage events can arrive after a refusal for writes
// made before it, and a later write can put back the very value storage held then; the ids order writes regardless.
const STAMP = "terminal:compose-draft-write";

// Drafts storage refused (quota, storage disabled), kept for this page's life so minimizing doesn't lose them.
// `over` is the draft storage held at the refusal and `anchor` the last stamp. The first later write is the event
// whose old stamp is `anchor`; from then on, every stamp event is a later write.
const unstored = new Map<string, { text: string; over: string | null; anchor: string | null; later: boolean }>();
// Another tab's write supersedes this page's copy, so a stale sheet compares against that write rather than its own.
// Registered here rather than in `subscribe`, so it runs with no sheet or Draft button mounted.
if (typeof window !== "undefined")
  window.addEventListener("storage", (e) => {
    if (e.key === null) unstored.clear();
    else if (e.key === STAMP) {
      const written = e.newValue?.slice(e.newValue.indexOf(" ") + 1);
      for (const [key, entry] of unstored) {
        entry.later ||= e.oldValue === entry.anchor;
        if (entry.later && key === written) unstored.delete(key);
      }
    }
    // A writer that stamps nothing still supersedes this copy once storage no longer holds what it held at the refusal.
    else if (e.key.startsWith(PREFIX) && safeGetItem(e.key) !== unstored.get(e.key)?.over) unstored.delete(e.key);
  });

function stamp(key: string): void {
  const before = safeGetItem(STAMP);
  const now = `${Math.random().toString(36).slice(2)}${Date.now().toString(36)} ${key}`;
  if (!safeSetItem(STAMP, now)) return;
  // This page's own write fires no event here, so it continues the chain from `anchor` itself.
  for (const entry of unstored.values()) if (!entry.later && entry.anchor === before) entry.anchor = now;
}

// A fresh token on every write and every opening of the sheet, so a discard's Undo can tell it is stale. Tokens
// rather than counts, so dropping a key's entry can't let an old Undo match a later one.
const versions = new Map<string, object>();
// Dismisses the Undo toast of the key's last discard, once that Undo no longer applies.
const undoDismissers = new Map<string, () => void>();

function bump(key: string): void {
  versions.set(key, {});
  const dismiss = undoDismissers.get(key);
  undoDismissers.delete(key);
  dismiss?.();
}

export function getComposeDraft(key: string): string {
  return unstored.get(key)?.text ?? safeGetItem(key) ?? "";
}

/** Kept exactly as typed; text that is only whitespace removes the draft. Whether storage took the change. */
export function setComposeDraft(key: string, text: string): boolean {
  bump(key);
  // A removal storage refuses leaves the old text there, so an empty entry here hides it until a reload.
  const stored = text.trim() ? safeSetItem(key, text) : safeRemoveItem(key);
  if (stored) {
    unstored.delete(key);
    stamp(key);
  } else
    unstored.set(key, {
      text: text.trim() ? text : "",
      over: safeGetItem(key),
      anchor: safeGetItem(STAMP),
      later: false,
    });
  for (const cb of listeners) cb();
  return stored;
}

/** Clears the draft only while it still holds `text`, so a sheet left open in another tab can't wipe the newer draft
 *  that tab saved. Whether it cleared. */
export function clearComposeDraftIfHeld(key: string, text: string): boolean {
  if (getComposeDraft(key) !== text) return false;
  setComposeDraft(key, "");
  return true;
}

/** The draft and whether storage holds it, read without side effects so a render can call it. */
export function readComposeDraft(key: string): { text: string; stored: boolean } {
  return { text: getComposeDraft(key), stored: !unstored.has(key) };
}

/** Marks the draft as opened in the sheet, so an Undo from before then no longer applies. Dismisses that Undo's toast,
 *  another component's state, so call it from an effect. */
export function markComposeDraftOpened(key: string): void {
  bump(key);
}

/**
 * Clears the draft if it still holds `text` and offers an Undo through `offerUndo`, which returns the toast's dismiss.
 * The Undo restores `text` only while nothing has written the draft or opened it since; the first such write or
 * opening dismisses it.
 */
export function discardComposeDraft(
  key: string,
  text: string,
  offerUndo: (undo: () => void) => (() => void) | undefined,
): void {
  if (!clearComposeDraftIfHeld(key, text)) return;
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
  // In-memory drafts, and discarded ones whose Undo is still on offer, have no stored key.
  for (const key of new Set([...unstored.keys(), ...undoDismissers.keys()])) {
    if (!activeSessionIds.has(sessionOf(key))) stale.push(key);
  }
  for (const key of stale) {
    safeRemoveItem(key);
    unstored.delete(key);
    // A gone Session's discard Undo must not write its draft back: invalidate it, dismiss its toast, forget the key.
    bump(key);
    versions.delete(key);
  }
  if (stale.length > 0) for (const cb of listeners) cb();
}
