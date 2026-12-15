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
// The newest description save sent for each Profile, from any mount of its field: a result counts only while no newer
// save has started, and a field mounted later waits on it.
const saves = new Map<string, { generation: number; request: Promise<SaveOutcome> }>();
let generations = 0;
// The text a save committed, for the clear that save made; a clear from a delete or a new name carries none.
const committedTexts = new Map<string, string>();

/** Sends `profile`'s next save; `send` is told, when its result lands, whether it is still the newest. */
export function sendSave(
  profile: string,
  send: (isNewest: () => boolean) => Promise<SaveOutcome>,
): Promise<SaveOutcome> {
  const generation = ++generations;
  const request = send(() => saves.get(profile)?.generation === generation);
  saves.set(profile, { generation, request });
  return request;
}

/** The newest save sent for `profile`, settled or not; null if none was. */
export function newestSave(profile: string): Promise<SaveOutcome> | null {
  return saves.get(profile)?.request ?? null;
}

/** Records the refused text for `profile`, or clears it with null, naming the text a save committed if one did. */
export function setRefusedDraft(profile: string, draft: RefusedDraft | null, committed?: string) {
  if (draft !== null && deleted.has(profile)) return;
  if (draft === null && !drafts.has(profile)) return;
  if (committed === undefined) committedTexts.delete(profile);
  else committedTexts.set(profile, committed);
  const next = new Map(drafts);
  if (draft === null) next.delete(profile);
  else next.set(profile, draft);
  drafts = next;
  for (const listener of listeners) listener();
}

/** Forgets a deleted Profile's refused text, and any refusal for it still on its way. */
export function forgetDeletedProfile(profile: string) {
  deleted.add(profile);
  saves.delete(profile);
  setRefusedDraft(profile, null);
}

/** A Profile created or renamed to `profile` starts with no refused text, and keeps its own. */
export function profileNamed(profile: string) {
  deleted.delete(profile);
  saves.delete(profile);
  setRefusedDraft(profile, null);
}

export function wasDeleted(profile: string): boolean {
  return deleted.has(profile);
}

export function refusedDraft(profile: string): RefusedDraft | null {
  return drafts.get(profile) ?? null;
}

/** Calls `onRefused` with each refused text `profile` gets after `seen`, the one the caller rendered with, including
 *  one that landed before this subscribed; returns the unsubscribe. */
export function watchRefusedDraft(
  profile: string,
  seen: RefusedDraft | null,
  onChange: (draft: RefusedDraft | null, committed: string | null) => void,
): () => void {
  let last = seen ?? undefined;
  const listener = () => {
    const draft = drafts.get(profile);
    if (draft !== last) onChange(draft ?? null, draft ? null : (committedTexts.get(profile) ?? null));
    last = draft;
  };
  listeners.add(listener);
  listener();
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
