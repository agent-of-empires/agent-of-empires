import type { RefObject } from "react";

import { getDraft, setDraft } from "../../lib/acpDrafts";

/** The mounted composer's field, set by the Composer inside one Session's runtime and cleared when it unmounts. */
export interface ComposerField {
  text: () => string;
  load: (text: string) => void;
}

/** The field's text, or the Session's stored draft once its composer is gone. */
export function composerFieldText(field: RefObject<ComposerField | null>, sessionId: string): string {
  return field.current?.text() ?? getDraft(sessionId);
}

/** Puts text back in the field, or in the Session's stored draft for its next composer. */
export function restoreComposerText(field: RefObject<ComposerField | null>, sessionId: string, text: string): void {
  if (field.current) field.current.load(text);
  else setDraft(sessionId, text);
}
