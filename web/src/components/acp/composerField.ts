import type { RefObject } from "react";

import { draftFromAnotherTab, getDraft, hasDraftAttachments } from "../../lib/acpDrafts";
import type { PromptAttachmentInput } from "../../lib/acpTypes";
import type { Revision } from "../../lib/attachmentStore";

/** The mounted composer's field, set by the Composer inside one Session's runtime and cleared when it unmounts. */
export interface ComposerField {
  /** Holds something a restore would take over: text, or a recalled queued message open for editing. */
  occupied: () => boolean;
  /** Focuses the field too when `focus`. */
  load: (text: string, focus?: boolean) => void;
  /** A message from it is on its way. Call the result with the text that was accepted, or with null once an unsent
   *  one is back in the field. */
  sending?: (text: string) => ((accepted: string | null) => void) | undefined;
}

/** A Session runtime's composer field and staged files, where a send that comes back unsent goes. */
export interface ComposerOwner {
  field: RefObject<ComposerField | null>;
  attachments: RefObject<PromptAttachmentInput[]>;
  /** False until the stored files have loaded: until then `attachments` may be missing some. */
  attachmentsLoaded: RefObject<boolean>;
  /** Resolves true once the files are stored; `sentAt` as in `setDraftAttachments`. */
  setAttachments: (attachments: PromptAttachmentInput[], sentAt?: Revision) => Promise<boolean>;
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

/** The mounted composer, when it holds nothing `text` would replace: no other text (here, or another tab's in the
 *  stored draft), no recalled message, and no staged or still-loading files. */
export function composerAcceptingRestore(sessionId: string, text: string): ComposerOwner | undefined {
  const owner = owners.get(sessionId);
  const field = owner?.field.current;
  if (!owner || !field || field.occupied()) return undefined;
  if (![text, ""].includes(getDraft(sessionId)) && draftFromAnotherTab(sessionId)) return undefined;
  // Files another tab stored after this box loaded are in storage only.
  return owner.attachmentsLoaded.current && owner.attachments.current.length === 0 && !hasDraftAttachments(sessionId)
    ? owner
    : undefined;
}
