import { useMemo, useRef, useState } from "react";
import type { AcpContext } from "./AcpRuntime";
import { BUTTON_PRIMARY } from "../../lib/surfaces";
import { needsYouItems } from "./needsYou";
import { NeedsYouSheet } from "./NeedsYouSheet";

interface Props {
  ctx: AcpContext;
  /** Puts the caret in the composer after Keep planning declines a plan. */
  onKeepPlanning: () => void;
}

/**
 * A phone's bar over the composer while the agent waits on you. A new request never opens the sheet on its own;
 * Answer does, on the oldest request.
 */
export function NeedsYouBar({ ctx, onKeepPlanning }: Props) {
  const { pendingApprovals, pendingElicitations } = ctx.state;
  const items = useMemo(
    () => needsYouItems(pendingApprovals, pendingElicitations),
    [pendingApprovals, pendingElicitations],
  );
  const [open, setOpen] = useState(false);
  const [index, setIndex] = useState(0);
  const answerRef = useRef<HTMLButtonElement>(null);

  // With nothing left the sheet resets, so the next request lands folded.
  if (items.length === 0 && (open || index !== 0)) {
    setOpen(false);
    setIndex(0);
  }
  const first = items[0];
  if (!first) return null;
  const current = Math.min(index, items.length - 1);

  const fold = () => {
    setOpen(false);
    answerRef.current?.focus();
  };
  const showInChat = (nonce: string) => {
    fold();
    const sheet = document.querySelector("[data-needs-you-sheet]");
    const card = [...document.querySelectorAll<HTMLElement>("[data-nonce]")].find(
      (el) => el.dataset.nonce === nonce && !sheet?.contains(el),
    );
    card?.scrollIntoView({ block: "center" });
  };

  // The bottom margin clears the composer's collapse tab, which hangs 16px above the composer.
  return (
    <section aria-label="Needs you" className="mx-2 mb-5" data-testid="needs-you-bar">
      <div className="flex min-h-11 items-center gap-2 rounded-xl border border-brand-700/40 bg-surface-850 py-1 pl-3 pr-1">
        <span className="size-2 shrink-0 rounded-full bg-status-waiting" aria-hidden />
        <p className="min-w-0 flex-1 truncate text-[15px] text-text-primary">
          <span className="font-medium">{first.label}</span>
          <span className="text-text-secondary">: {first.title}</span>
        </p>
        <span role="status" className="shrink-0 text-meta text-text-secondary">
          {items.length > 1 ? `${items.length} need you` : ""}
        </span>
        <button
          ref={answerRef}
          type="button"
          onClick={() => {
            setIndex(0);
            setOpen(true);
          }}
          className={BUTTON_PRIMARY}
        >
          Answer
        </button>
      </div>
      <div data-needs-you-sheet>
        <NeedsYouSheet
          items={items}
          index={current}
          open={open}
          snapshotSeen={ctx.snapshotSeen}
          onIndex={setIndex}
          onFold={fold}
          onShowInChat={showInChat}
          onKeepPlanning={() => {
            setOpen(false);
            onKeepPlanning();
          }}
          resolveApproval={ctx.resolveApproval}
          resolveElicitation={ctx.resolveElicitation}
        />
      </div>
    </section>
  );
}
