import { useEffect, useMemo, useRef, useState } from "react";
import type { AcpContext } from "./AcpRuntime";
import { BUTTON_PRIMARY } from "../../lib/surfaces";
import { needsYouItems } from "./needsYou";
import { NeedsYouSheet } from "./NeedsYouSheet";

interface Props {
  ctx: Pick<AcpContext, "snapshotSeen" | "resolveApproval" | "resolveElicitation"> & {
    state: Pick<AcpContext["state"], "pendingApprovals" | "pendingElicitations">;
  };
  canDecide: (nonce: string) => boolean;
  /** Puts the caret in the composer after Keep planning declines a plan. */
  onKeepPlanning: () => void;
  /** Takes focus when the last request goes while the sheet holds it. */
  onEmptied: () => void;
}

/**
 * A phone's bar over the composer while the agent waits on you. A new request never opens the sheet on its own;
 * Answer does, on the oldest request.
 */
export function NeedsYouBar({ ctx, canDecide, onKeepPlanning, onEmptied }: Props) {
  const { pendingApprovals, pendingElicitations } = ctx.state;
  const items = useMemo(
    () => needsYouItems(pendingApprovals, pendingElicitations),
    [pendingApprovals, pendingElicitations],
  );
  const [open, setOpen] = useState(false);
  // The request shown, by nonce, and where it was, to fall back to that place once it goes.
  const [selected, setSelected] = useState<{ nonce: string; index: number } | null>(null);
  // Counts the user's own moves (opening, folding, stepping, a press or click in the sheet, a key while it's open), so a Keep
  // planning that settles late still acts after the queue moves on by itself, but not after the user did.
  const moves = useRef(0);
  const moved = () => {
    moves.current += 1;
  };
  const answerRef = useRef<HTMLButtonElement>(null);
  // On window, in capture: the sheet's focus trap stops a wrapping Tab at the document, before React's handlers.
  useEffect(() => {
    if (!open) return;
    const onKey = () => {
      moves.current += 1;
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open]);

  // With nothing left the sheet resets, so the next request lands folded.
  if (items.length === 0 && (open || selected)) {
    setOpen(false);
    setSelected(null);
  }
  const found = selected ? items.findIndex((item) => item.nonce === selected.nonce) : 0;
  const current = found < 0 ? Math.min(selected?.index ?? 0, items.length - 1) : found;
  if (selected && items[current] && (items[current].nonce !== selected.nonce || current !== selected.index))
    setSelected({ nonce: items[current].nonce, index: current });
  const first = items[0];
  if (!first) return null;

  const select = (index: number) => {
    const item = items[index];
    if (item) setSelected({ nonce: item.nonce, index });
  };
  const fold = () => {
    setOpen(false);
    moved();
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
            select(0);
            setOpen(true);
            moved();
          }}
          className={BUTTON_PRIMARY}
        >
          Answer
        </button>
      </div>
      {/* A press counts from its start: holding the next request's Allow runs its hold before any click. */}
      <div data-needs-you-sheet onPointerDownCapture={moved} onClickCapture={moved}>
        <NeedsYouSheet
          items={items}
          index={current}
          open={open}
          moves={() => moves.current}
          snapshotSeen={ctx.snapshotSeen}
          canDecide={canDecide(items[current]!.nonce)}
          onIndex={(index) => {
            select(index);
            moved();
          }}
          onFold={fold}
          onShowInChat={showInChat}
          onKeepPlanning={(at) => {
            if (moves.current !== at) return;
            setOpen(false);
            onKeepPlanning();
          }}
          onGone={onEmptied}
          resolveApproval={ctx.resolveApproval}
          resolveElicitation={ctx.resolveElicitation}
        />
      </div>
    </section>
  );
}
