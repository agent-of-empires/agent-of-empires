import { safeGetItem, safeRemoveItem, safeSetItem } from "../../lib/safeStorage";
import type { WizardData } from "./wizardReducer";

// Per-browser view state: what a plain New session held when it closed without launching,
// so closing it by accident loses nothing. Cleared once a create is accepted.
export const SESSION_DRAFT_KEY = "aoe-new-session-draft";

/** Fields a user edits in order, replayed through the reducer so each sets its dirty flag again. */
export type DraftEdits = Array<[string, unknown]>;

// Probe results and one-off choices describe the moment, not what the user wanted.
const NOT_DRAFTED = new Set(["pathIsGitRepo", "pullLatestImage", "importAcpSessionId"]);

export function loadDraft(): DraftEdits {
  try {
    const parsed: unknown = JSON.parse(safeGetItem(SESSION_DRAFT_KEY) ?? "[]");
    return Array.isArray(parsed)
      ? parsed.filter((e): e is [string, unknown] => Array.isArray(e) && typeof e[0] === "string")
      : [];
  } catch {
    return [];
  }
}

/** Saves the current value of each edited field, in the order first edited. */
export function saveDraft(data: WizardData, edited: Iterable<string>): void {
  const edits: DraftEdits = [...edited].filter((f) => !NOT_DRAFTED.has(f)).map((f) => [f, data[f]]);
  if (edits.length === 0) safeRemoveItem(SESSION_DRAFT_KEY);
  else safeSetItem(SESSION_DRAFT_KEY, JSON.stringify(edits));
}

export function clearDraft(): void {
  safeRemoveItem(SESSION_DRAFT_KEY);
}
