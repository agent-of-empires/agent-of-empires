import { useId, useState, type ReactNode } from "react";
import type { SettingsIntroId } from "../../lib/settingsIntros";
import { BUTTON_INLINE, CARD } from "../../lib/surfaces";

// Copy explains what a tab is for and never states a setting's current value.
const INTROS: Record<SettingsIntroId, { summary: ReactNode; details: string }> = {
  worktree: {
    summary: "Give each Session its own copy of the branch, so two Agents never overwrite each other's files.",
    details:
      "One git worktree per session. The path template expands {repo-name}, {branch} and {session-id}. The bare-repo template is under Advanced.",
  },
  plugins: {
    summary:
      "Plugins add features to AoE. Featured ones have releases pinned in AoE, by a maintainer or, for agent-of-empires repositories that require an approval for changes, automatically. Install shows what a plugin asks for before anything runs.",
    details:
      "Marketplace lists GitHub repositories tagged aoe-plugin. Featured means this version of AoE has pinned releases of it; the latest may not be one. An automatic pin is a stable release from the repository's default branch. A pin doesn't mean that someone reviewed the code.",
  },
  "structured-view": {
    summary: "Choose the model, mode and thinking level each agent starts with, so you don't set them every time.",
    details:
      "Applies to Structured view sessions. The options come from what each agent last advertised, so new models appear automatically. Thinking level can be set per model.",
  },
};

export function SettingsIntro({ id, onFold }: { id: SettingsIntroId; onFold: () => void }) {
  const [open, setOpen] = useState(false);
  const detailsId = useId();
  const { summary, details } = INTROS[id];
  return (
    <section aria-label="About this tab" className={`${CARD} py-3 text-sm leading-relaxed text-text-primary`}>
      <p>{summary}</p>
      <p
        id={detailsId}
        hidden={!open}
        className="mt-3 border-t border-surface-700/60 pt-3 text-meta text-text-secondary"
      >
        {details}
      </p>
      <div className="mt-2 flex flex-wrap gap-2">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={detailsId}
          onClick={() => setOpen((o) => !o)}
          className={BUTTON_INLINE}
        >
          Details <span aria-hidden="true">{open ? "⌄" : "›"}</span>
        </button>
        <button type="button" onClick={onFold} className={BUTTON_INLINE}>
          Got it
        </button>
      </div>
    </section>
  );
}

export function SettingsIntroReopen({ onReopen }: { onReopen: () => void }) {
  return (
    <button
      type="button"
      onClick={onReopen}
      aria-label="About this tab"
      className="inline-flex min-h-8 cursor-pointer items-center gap-1 text-meta text-text-secondary hover:text-text-primary"
    >
      <span aria-hidden="true">ⓘ</span>
      About
    </button>
  );
}
