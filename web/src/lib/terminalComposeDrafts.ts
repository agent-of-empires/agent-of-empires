// Paired shells' Compose drafts, one per shell, in localStorage: per-browser view state, so a draft survives a Session
// switch or a reload on this device. The agent terminal's Compose uses the Session's text draft in `acpDrafts`.
// `useOrphanSweep` removes a deleted Session's drafts.

import { adoptComposeDraft } from "./acpDrafts";
import type { ComposeDrafts } from "./composeDrafts";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

const PREFIX = "terminal:compose-draft-v2:";
// Drafts stored as plain text before ids (v1.28.0), moved under PREFIX when the page loads.
const OLD_PREFIX = "terminal:compose-draft:";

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
// the value storage held at the refusal. `theirs`: not stored so that another tab's newer draft stays stored; it then
// lasts until this page stores, sends or discards the draft.
const unstored = new Map<string, { text: string; over: string | null; theirs?: boolean }>();
// Another tab's write supersedes this page's copy once storage no longer holds `over`, however late its event comes.
// With no draft stored at the refusal, any record announced since is such a write, even if a removal took it away again.
// Known limit: a write from before the refusal that a removal took away, announced late, reads the same and drops it.
// Registered here rather than in `subscribe`, so it runs with no sheet or Draft button mounted.
if (typeof window !== "undefined")
  window.addEventListener("storage", (e) => {
    if (e.key === null) return unstored.clear();
    const refused = e.key.startsWith(PREFIX) ? unstored.get(e.key) : undefined;
    // Text that already yielded to another tab stays on this page however often that tab saves again.
    if (refused?.theirs) return;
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

// A draft already stored under PREFIX wins, so one typed in a v1.28.0 tab beside a newer one can be lost. An agent
// terminal's draft then joins the Session's text draft. A copy storage refuses leaves the old key for the next load.
function moveOldDrafts(): void {
  const old: string[] = [];
  const agent: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const key = window.localStorage.key(i);
      if (key?.startsWith(OLD_PREFIX)) old.push(key);
      else if (key?.startsWith(PREFIX) && surfaceOf(key) === "agent") agent.push(key);
    }
  } catch {
    return;
  }
  for (const from of old) {
    const key = PREFIX + from.slice(OLD_PREFIX.length);
    const text = safeGetItem(from);
    if (text?.trim() && !storedDraft(key) && !safeSetItem(key, record(text))) continue;
    safeRemoveItem(from);
    if (surfaceOf(key) === "agent") agent.push(key);
  }
  for (const key of agent) if (adoptComposeDraft(sessionOf(key), storedDraft(key))) safeRemoveItem(key);
}
if (typeof window !== "undefined") moveOldDrafts();

export function getComposeDraft(key: string): string {
  const refused = unstored.get(key);
  if (refused) return refused.text;
  return storedDraft(key);
}

/** Kept exactly as typed; text that is only whitespace removes the draft. Whether storage took the change. */
export function setComposeDraft(key: string, text: string): boolean {
  bump(key);
  const kept = text.trim() ? text : "";
  // A full storage can refuse even an empty record where removing the key would succeed. A clear refused both ways
  // leaves the old text there, so an empty entry here hides it until a reload.
  const stored = safeSetItem(key, record(kept)) || (!kept && safeRemoveItem(key));
  if (stored) unstored.delete(key);
  else unstored.set(key, { text: kept, over: safeGetItem(key) });
  for (const cb of listeners) cb();
  return stored;
}

/** Stores `text` only while storage still holds `shown`, what the sheet showed before a late write; otherwise keeps it
 *  for this page's life, so a newer draft another tab stored meanwhile stays stored. Whether storage took it. */
export function setComposeDraftIfHeld(key: string, text: string, shown: string): boolean {
  if (storedDraft(key) === (shown.trim() ? shown : "")) return setComposeDraft(key, text);
  bump(key);
  unstored.set(key, { text: text.trim() ? text : "", over: safeGetItem(key), theirs: true });
  for (const cb of listeners) cb();
  return false;
}

/** Clears the draft only while it still holds `text`, so a sheet left open in another tab can't wipe the newer draft
 *  that tab saved. Whether it cleared. */
export function clearComposeDraftIfHeld(key: string, text: string): boolean {
  if (getComposeDraft(key) !== text) return false;
  if (unstored.get(key)?.theirs) {
    bump(key);
    unstored.delete(key);
    for (const cb of listeners) cb();
  } else setComposeDraft(key, "");
  return true;
}

/** The draft the sheet opens with and whether storage holds it. */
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
  // A copy kept over another tab's draft comes back as that copy, leaving their draft stored.
  const kept = unstored.get(key)?.theirs ? safeGetItem(key) : undefined;
  if (!clearComposeDraftIfHeld(key, text)) return;
  const at = versions.get(key);
  const dismiss = offerUndo(() => {
    if (versions.get(key) !== at) return;
    if (kept === undefined) {
      if (getComposeDraft(key) === "") setComposeDraft(key, text);
    } else if (safeGetItem(key) === kept) {
      bump(key);
      unstored.set(key, { text, over: kept, theirs: true });
      for (const cb of listeners) cb();
    }
  });
  if (dismiss) undoDismissers.set(key, dismiss);
}

/** A paired shell's Compose draft. */
export function shellComposeDrafts(key: string): ComposeDrafts {
  return {
    read: () => readComposeDraft(key),
    save: (text) => setComposeDraft(key, text),
    saveLate: (text, shown) => setComposeDraftIfHeld(key, text, shown),
    clearSent: (text) => void clearComposeDraftIfHeld(key, text),
    discard: (text, offerUndo) => discardComposeDraft(key, text, offerUndo),
    markOpened: () => markComposeDraftOpened(key),
    subscribe,
    has: () => getComposeDraft(key) !== "",
  };
}

// `<session_id>:<surface>:<index>`, read from the right in case an id holds a colon.
function surfaceOf(key: string): string | undefined {
  return key.split(":").at(-2);
}

function sessionOf(key: string): string {
  return key
    .slice((key.startsWith(PREFIX) ? PREFIX : OLD_PREFIX).length)
    .split(":")
    .slice(0, -2)
    .join(":");
}

/** The Sessions with a Compose draft stored in this browser. */
export function storedComposeDraftSessionIds(): string[] {
  const ids: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const key = window.localStorage.key(i);
      if (key?.startsWith(PREFIX) || key?.startsWith(OLD_PREFIX)) ids.push(sessionOf(key));
    }
  } catch {
    // Storage unavailable.
  }
  return ids;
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
