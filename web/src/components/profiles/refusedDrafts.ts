import { useSyncExternalStore } from "react";
import type { SaveOutcome } from "../../lib/api";

/** Description text a save didn't take, and how it failed. */
export interface RefusedDraft {
  text: string;
  outcome: Exclude<SaveOutcome, "committed">;
}

// Kept above the Profiles page, in memory, so a refusal that lands after the page unmounts (leaving Settings for
// another tab) is shown again when it mounts. A reload drops it.
let drafts: Readonly<Record<string, RefusedDraft>> = {};
const listeners = new Set<() => void>();
// Profiles deleted from this page. A refusal landing for one afterwards (its field resends on unmount) isn't kept.
const deleted = new Set<string>();

/** Records the refused text for `profile`, or clears it with null. */
export function setRefusedDraft(profile: string, draft: RefusedDraft | null) {
  if (draft !== null && deleted.has(profile)) return;
  if (draft === null && !(profile in drafts)) return;
  if (draft === null) {
    const { [profile]: _, ...rest } = drafts;
    drafts = rest;
  } else {
    drafts = { ...drafts, [profile]: draft };
  }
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

export function refusedDraft(profile: string): RefusedDraft | null {
  return drafts[profile] ?? null;
}

export function useRefusedDrafts(): Readonly<Record<string, RefusedDraft>> {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    () => drafts,
  );
}
