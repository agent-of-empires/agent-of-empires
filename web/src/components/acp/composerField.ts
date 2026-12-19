import type { RefObject } from "react";

import type { PromptAttachmentInput } from "../../lib/acpTypes";

/** The mounted composer's field, set by the Composer inside one Session's runtime and cleared when it unmounts. */
export interface ComposerField {
  /** Holds something a restore would take over: text, or a recalled queued message open for editing. */
  occupied: () => boolean;
  load: (text: string) => void;
}

/** A Session runtime's composer field and staged files, where a send that comes back unsent goes. */
export interface ComposerOwner {
  field: RefObject<ComposerField | null>;
  attachments: RefObject<PromptAttachmentInput[]>;
  /** False until the stored files have loaded: until then `attachments` may be missing some. */
  attachmentsLoaded: RefObject<boolean>;
  setAttachments: (attachments: PromptAttachmentInput[]) => void;
}

const owners = new Map<string, ComposerOwner>();

/** Makes `owner` the Session's current one, so a send settling after a reopen reaches the composer on screen. The
 *  returned cleanup clears it only while it is still the current one. */
export function claimComposer(sessionId: string, owner: ComposerOwner): () => void {
  owners.set(sessionId, owner);
  return () => {
    if (owners.get(sessionId) === owner) owners.delete(sessionId);
  };
}

/** The Session's mounted runtime's composer, if one is mounted. */
export function composerOwner(sessionId: string): ComposerOwner | undefined {
  return owners.get(sessionId);
}
