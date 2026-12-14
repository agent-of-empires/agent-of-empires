import { useSyncExternalStore } from "react";
import type { SaveOutcome } from "../../lib/api";

/** Description text a save didn't take, and how it failed. */
export interface RefusedDraft {
  text: string;
  outcome: Exclude<SaveOutcome, "committed">;
}

// Kept above the Profiles page, in memory, so a refusal that lands after the page unmounts (leaving Settings for
// another tab) is shown again when it mounts. A reload drops it. A Map, as a Profile may be named like an Object key.
let drafts: ReadonlyMap<string, RefusedDraft> = new Map();
const listeners = new Set<() => void>();
// Profiles deleted from this page. A refusal landing for one afterwards isn't kept, and its field sends nothing more.
const deleted = new Set<string>();

/** Records the refused text for `profile`, or clears it with null. */
export function setRefusedDraft(profile: string, draft: RefusedDraft | null) {
  if (draft !== null && deleted.has(profile)) return;
  if (draft === null && !drafts.has(profile)) return;
  const next = new Map(drafts);
  if (draft === null) next.delete(profile);
  else next.set(profile, draft);
  drafts = next;
  for (const listener of listeners) listener();
}

/** Forgets a deleted Profile's refused text, and any refusal for it still on its way. */
export function forgetDeletedProfile(profile: string) {
  deleted.add(profile);
  setRefusedDraft(profile, null);
}

/** A Profile created or renamed to `profile` starts with no refused text, and keeps its own. */
export function profileNamed(profile: string) {
  deleted.delete(profile);
  setRefusedDraft(profile, null);
}

export function wasDeleted(profile: string): boolean {
  return deleted.has(profile);
}

export function refusedDraft(profile: string): RefusedDraft | null {
  return drafts.get(profile) ?? null;
}

/** Calls `onRefused` each time `profile` gets newly refused text; returns the unsubscribe. */
export function watchRefusedDraft(profile: string, onRefused: (draft: RefusedDraft) => void): () => void {
  let last = drafts.get(profile);
  const listener = () => {
    const draft = drafts.get(profile);
    if (draft && draft !== last) onRefused(draft);
    last = draft;
  };
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useRefusedDrafts(): ReadonlyMap<string, RefusedDraft> {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    () => drafts,
  );
}
