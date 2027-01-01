import type { SuggestionPrepared } from "./types";
import type { WizardPrefill } from "../components/session-wizard/SessionWizard";

export const STALE_NOTICE = "That suggestion changed. Refreshing the list.";

export function toWizardPrefill(
  p: SuggestionPrepared,
  source: NonNullable<WizardPrefill["source"]>,
  kind?: { providerId: string; criterion: string },
  suggestion?: WizardPrefill["suggestion"],
  suggestionTrigger?: string,
): WizardPrefill {
  return {
    source,
    template: kind,
    suggestion,
    suggestionTrigger,
    title: p.title || undefined,
    path: p.project?.path,
    // No resolved project: open the picker, so the prompt never lands in the last-used repo.
    initialTab: p.project ? undefined : "recent",
    // Only a saved preset's agent is a choice; the fallback must leave a later project's to apply.
    tool: p.customized ? p.tool : undefined,
    useStructuredView: p.view ? p.view === "structured" : undefined,
    useWorktree: p.worktree,
    yoloMode: p.yolo,
    useSandbox: p.sandbox,
    // A blank initial_prompt is rejected by POST /api/sessions, so send none.
    initialPrompt: p.initial_prompt || undefined,
  };
}
