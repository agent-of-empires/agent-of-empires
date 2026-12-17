// Compose drafts, one per Session terminal, in localStorage: per-browser view state, so a draft survives a Session
// switch or a reload on this device. `useOrphanSweep` removes a deleted Session's drafts.

import { useSyncExternalStore } from "react";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

const PREFIX = "terminal:compose-draft-v2:";
// Drafts stored as plain text before ids (v1.28.0), read while no draft is stored under PREFIX. Never copied: a copy
// can't tell whether another tab has since stored a newer draft under PREFIX.
const OLD_PREFIX = "terminal:compose-draft:";

function oldKey(key: string): string {
  return OLD_PREFIX + key.slice(PREFIX.length);
}

// The old key's text the sheet opened with, until this page reads a stored draft. A store removes the old key only
// while it still holds that text, so a draft a v1.28.0 tab writes there later is kept, and shows once this page's
// draft is empty.
const shownOld = new Map<string, string>();
// Old text this page replaced but storage wouldn't remove, hidden for the page's life. Known limit: a reload shows it.
const replacedOld = new Map<string, string>();

function dropShownOld(key: string): void {
  const old = safeGetItem(oldKey(key));
  if (old === null || old !== shownOld.get(key)) return;
  shownOld.delete(key);
  if (!safeRemoveItem(oldKey(key))) replacedOld.set(key, old);
}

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

// A stored draft is `<id>\u001f<text>` with a fresh id per write, so every later write changes the stored value, even
// one that puts back the same text or clears it (an empty text).
const SEP = "\u001f";

// Drafts storage refused (quota, storage disabled), kept for this page's life so minimizing doesn't lose them, with
// the value storage held at the refusal.
const unstored = new Map<string, { text: string; over: string | null }>();
// Another tab's write supersedes this page's copy once storage no longer holds `over`, however late its event comes.
// With no draft stored at the refusal, any record announced since is such a write, even if a removal took it away again.
// Known limit: a write from before the refusal that a removal took away, announced late, reads the same and drops it.
// Registered here rather than in `subscribe`, so it runs with no sheet or Draft button mounted.
if (typeof window !== "undefined")
  window.addEventListener("storage", (e) => {
    if (e.key === null) return unstored.clear();
    const refused = e.key.startsWith(PREFIX) ? unstored.get(e.key) : undefined;
    if (refused && (safeGetItem(e.key) !== refused.over || (refused.over === null && e.newValue !== null)))
      unstored.delete(e.key);
  });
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

function record(text: string): string {
  return `${Math.random().toString(36).slice(2)}${Date.now().toString(36)}${SEP}${text}`;
}

function storedDraft(key: string): string {
  const stored = safeGetItem(key);
  return stored === null ? "" : stored.slice(stored.indexOf(SEP) + 1);
}

export function getComposeDraft(key: string): string {
  const refused = unstored.get(key);
  if (refused) return refused.text;
  const text = storedDraft(key);
  if (text) {
    shownOld.delete(key);
    return text;
  }
  const old = safeGetItem(oldKey(key));
  return !old?.trim() || old === replacedOld.get(key) ? "" : old;
}

/** Kept exactly as typed; text that is only whitespace removes the draft. Whether storage took the change. */
export function setComposeDraft(key: string, text: string): boolean {
  bump(key);
  const kept = text.trim() ? text : "";
  // A full storage can refuse even an empty record where removing the key would succeed. A clear refused both ways
  // leaves the old text there, so an empty entry here hides it until a reload.
  const stored = safeSetItem(key, record(kept)) || (!kept && safeRemoveItem(key));
  if (stored) {
    unstored.delete(key);
    dropShownOld(key);
  } else unstored.set(key, { text: kept, over: safeGetItem(key) });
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

/** A delivery receipt may clear only the draft revision submitted to the pane. */
export function captureComposeDraftClear(key: string, text: string): () => boolean {
  const local = unstored.get(key);
  const stored = safeGetItem(key);
  const separator = stored?.indexOf(SEP) ?? -1;
  if (!local && (separator === -1 || stored?.slice(separator + 1) !== text)) return () => false;
  return () => {
    if (unstored.get(key) !== local || safeGetItem(key) !== stored) return false;
    shownOld.delete(key);
    return clearComposeDraftIfHeld(key, text);
  };
}

/** The draft the sheet opens with and whether storage holds it. Old-key text it returns is what this page's next
 *  store removes; reading it again is harmless, so a render can call it. */
export function readComposeDraft(key: string): { text: string; stored: boolean } {
  const text = getComposeDraft(key);
  const stored = !unstored.has(key);
  if (stored && text && !storedDraft(key)) shownOld.set(key, text);
  return { text, stored };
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
  return key
    .slice((key.startsWith(PREFIX) ? PREFIX : OLD_PREFIX).length)
    .split(":")
    .slice(0, -2)
    .join(":");
}

/** Removes the drafts of Sessions not in `activeSessionIds`. */
export function sweepOrphanComposeDrafts(activeSessionIds: ReadonlySet<string>): void {
  const stale: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const key = window.localStorage.key(i);
      if (!key?.startsWith(PREFIX) && !key?.startsWith(OLD_PREFIX)) continue;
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
