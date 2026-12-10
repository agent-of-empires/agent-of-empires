import { safeGetItem, safeRemoveItem, safeSetItem } from "../../lib/safeStorage";
import type { WizardData } from "./wizardReducer";

// Per-browser view state: what a plain New session held when it closed without launching,
// so closing it by accident loses nothing. A create that is accepted leaves only later edits.
export const SESSION_DRAFT_KEY = "aoe-new-session-draft";

/** Fields a user edits in order, replayed through the reducer so each sets its dirty flag again. */
export type DraftEdits = Array<[string, unknown]>;

/** The stored draft as read: its edits, and its bytes, which say whose draft it is when it is dropped. */
export interface StoredDraft {
  edits: DraftEdits;
  raw: string | null;
}

// Probe results and one-off choices describe the moment, not what the user wanted. Environment
// values, extra args and a command override can carry secrets (tokens, keys), which stay out of
// browser storage.
const NOT_DRAFTED = new Set([
  "pathIsGitRepo",
  "pullLatestImage",
  "importAcpSessionId",
  "extraEnv",
  "hookEnv",
  "extraArgs",
  "commandOverride",
]);

// A model and effort belong to an agent, and choosing an agent resets them, so the agent goes first.
const AGENT_SCOPED = new Set(["agentModel", "agentEffort"]);
function agentFirst(edits: DraftEdits): DraftEdits {
  const tool = edits.findIndex(([field]) => field === "tool");
  const scoped = edits.findIndex(([field]) => AGENT_SCOPED.has(field));
  if (tool < 0 || scoped < 0 || tool < scoped) return edits;
  const next = [...edits];
  next.splice(scoped, 0, ...next.splice(tool, 1));
  return next;
}

export function loadDraft(): StoredDraft {
  const raw = safeGetItem(SESSION_DRAFT_KEY);
  try {
    const parsed: unknown = JSON.parse(raw ?? "[]");
    const edits = Array.isArray(parsed)
      ? parsed.filter(
          (e): e is [string, unknown] => Array.isArray(e) && typeof e[0] === "string" && !NOT_DRAFTED.has(e[0]),
        )
      : [];
    return { edits: agentFirst(edits), raw };
  } catch {
    return { edits: [], raw };
  }
}

/** Saves the current value of each edited field, in the order first edited, over the form's `own`
 *  draft; returns what it stored. */
export function saveDraft(data: WizardData, edited: Iterable<string>, own: string | null): string | null {
  const edits: DraftEdits = [...edited].filter((f) => !NOT_DRAFTED.has(f)).map((f) => [f, data[f]]);
  if (edits.length === 0) {
    clearDraft(own);
    return null;
  }
  const raw = JSON.stringify(edits);
  safeSetItem(SESSION_DRAFT_KEY, raw);
  return raw;
}

/** Clears the draft only while it is still `own`, so a newer form's draft, here or in another tab, stays. */
export function clearDraft(own: string | null): void {
  if (own !== null && safeGetItem(SESSION_DRAFT_KEY) === own) safeRemoveItem(SESSION_DRAFT_KEY);
}

/** Ends a launched form's draft. Fields edited since `sent` was read were neither sent nor
 *  saved, so they become the draft; a newer form's draft still wins. */
export function settleDraft(
  data: WizardData,
  sent: WizardData | null,
  edited: Iterable<string>,
  own: string | null,
): string | null {
  const after = sent ? [...edited].filter((f) => JSON.stringify(data[f]) !== JSON.stringify(sent[f])) : [];
  const stored = safeGetItem(SESSION_DRAFT_KEY);
  if (after.length > 0 && (stored === null || stored === own)) return saveDraft(data, after, own);
  clearDraft(own);
  return null;
}
