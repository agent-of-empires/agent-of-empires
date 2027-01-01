import { useSyncExternalStore } from "react";

/** Where a Compose sheet keeps its draft: the Session's text draft for the agent terminal, its own for a shell. */
export interface ComposeDrafts {
  /** The text to open with, and whether storage holds it. */
  read: () => { text: string; stored: boolean };
  /** An edit; whether storage took it. */
  save: (text: string) => boolean;
  /** Dictation's late write, which a newer draft another tab stored since `shown` wins over. */
  saveLate: (text: string, shown: string) => boolean;
  /** After a delivered Send of `text`; a newer draft another tab stored stays. */
  clearSent: (text: string) => void;
  /** Clears `text` and offers an Undo, which applies until the draft is written or opened again. */
  discard: (text: string, offerUndo: (undo: () => void) => (() => void) | undefined) => void;
  /** Opening the sheet, after which an earlier discard's Undo no longer applies. */
  markOpened: () => void;
  subscribe: (cb: () => void) => () => void;
  has: () => boolean;
}

/** Whether `drafts` holds a draft, following writes from this tab and others. */
export function useComposeDraftSaved(drafts: ComposeDrafts): boolean {
  return useSyncExternalStore(drafts.subscribe, drafts.has);
}
