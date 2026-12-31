import type { MouseEvent } from "react";
import { InfoPopover } from "./InfoPopover";
import { BUTTON_INLINE } from "../../lib/surfaces";

/** What the Worktree row turns on, with a link to its settings. */
export function WorktreeInfo({ onOpenSettings }: { onOpenSettings: () => void }) {
  const open = (e: MouseEvent) => {
    // A modified click keeps the browser's own new-tab or new-window behaviour.
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    onOpenSettings();
  };
  return (
    <InfoPopover title="What's a worktree?">
      <p className="mt-1 text-text-secondary">
        A separate copy of the repo on its own branch, so this Session&apos;s changes don&apos;t touch your main
        checkout. Moving the Session to Trash keeps it. Deleting it for good may remove it.
      </p>
      <a href="/settings/worktrees" onClick={open} className={`${BUTTON_INLINE} mt-2`}>
        Worktree settings ›
      </a>
    </InfoPopover>
  );
}
