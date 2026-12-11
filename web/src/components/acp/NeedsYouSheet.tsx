import { useLayoutEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { useSwipeToClose } from "../../hooks/useSwipeToClose";
import type { ApprovalDecision, ElicitationResolution } from "../../lib/acpTypes";
import { BACKDROP, BUTTON_GHOST, BUTTON_SECONDARY, SHEET, SHEET_HANDLE } from "../../lib/surfaces";
import { ApprovalCard } from "./ApprovalCard";
import { AskUserQuestionCard } from "./AskUserQuestionCard";
import type { NeedsYouItem } from "./needsYou";
import { PROMPT_ERROR } from "./promptCard";
import { UrlElicitationCard } from "./UrlElicitationCard";

interface Props {
  items: NeedsYouItem[];
  index: number;
  open: boolean;
  snapshotSeen: boolean;
  onIndex: (index: number) => void;
  onFold: () => void;
  onShowInChat: (nonce: string) => void;
  onKeepPlanning: () => void;
  resolveApproval: (nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>;
  resolveElicitation: (nonce: string, resolution: ElicitationResolution) => Promise<void>;
}

/**
 * The phone's sheet over the needs-you bar. It stays mounted while folded, each request's card under its nonce, so a
 * half-answered question keeps its picks until it is answered or goes away.
 */
export function NeedsYouSheet(props: Props) {
  const { items, index, open, onIndex, onFold, onShowInChat } = props;
  const dialogRef = useRef<HTMLDivElement>(null);
  const [refused, setRefused] = useState<string | null>(null);
  const current = items[index];
  useFocusTrap(() => dialogRef.current, { active: open });
  const swipe = useSwipeToClose(dialogRef, open ? onFold : undefined);

  // A swipe that folded the sheet leaves its offset behind, since the sheet stays mounted.
  useLayoutEffect(() => {
    const el = dialogRef.current;
    if (!open || !el) return;
    el.style.transform = "";
    el.style.transition = "";
    el.focus();
  }, [open, current?.nonce]);

  if (!current) return null;

  const keepPlanning = async (nonce: string) => {
    setRefused(null);
    try {
      await props.resolveApproval(nonce, "Deny");
    } catch {
      return setRefused(nonce);
    }
    props.onKeepPlanning();
  };

  const onKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "Escape") return;
    e.preventDefault();
    onFold();
  };

  return (
    <div hidden={!open} className="fixed inset-0 z-40 flex flex-col justify-end">
      <div className={`absolute inset-0 ${BACKDROP}`} onClick={onFold} aria-hidden />
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label={`${current.label}: ${current.title}`}
        tabIndex={-1}
        onKeyDown={onKeyDown}
        className={`relative flex max-h-[85dvh] flex-col gap-2 px-3 pb-[max(12px,env(safe-area-inset-bottom))] outline-none ${SHEET}`}
      >
        <div {...swipe} className="touch-none">
          <div className={SHEET_HANDLE} aria-hidden />
          <div className="flex items-center gap-1 pt-1">
            {items.length > 1 && (
              <>
                <button
                  type="button"
                  aria-label="Previous request"
                  disabled={index === 0}
                  onClick={() => onIndex(index - 1)}
                  className={BUTTON_GHOST}
                >
                  ‹
                </button>
                <span className="text-meta text-text-secondary">
                  {index + 1} of {items.length}
                </span>
                <button
                  type="button"
                  aria-label="Next request"
                  disabled={index === items.length - 1}
                  onClick={() => onIndex(index + 1)}
                  className={BUTTON_GHOST}
                >
                  ›
                </button>
              </>
            )}
            <span className="flex-1" />
            <button type="button" onClick={() => onShowInChat(current.nonce)} className={BUTTON_GHOST}>
              Show in chat
            </button>
          </div>
        </div>
        <div className="min-h-0 overflow-y-auto">
          {items.map((item, i) => (
            <div key={item.nonce} hidden={i !== index} className="flex flex-col gap-2">
              {"approval" in item ? (
                <ApprovalCard
                  approval={item.approval}
                  onResolve={(decision, optionId) => props.resolveApproval(item.nonce, decision, optionId)}
                />
              ) : item.elicitation.mode === "url" ? (
                <UrlElicitationCard
                  elicitation={item.elicitation}
                  stale={!props.snapshotSeen}
                  onResolve={(resolution) => props.resolveElicitation(item.nonce, resolution)}
                />
              ) : (
                <AskUserQuestionCard
                  elicitation={item.elicitation}
                  onResolve={(resolution) => props.resolveElicitation(item.nonce, resolution)}
                />
              )}
              {item.kind === "plan" && (
                <>
                  <button type="button" onClick={() => void keepPlanning(item.nonce)} className={BUTTON_SECONDARY}>
                    Keep planning
                  </button>
                  {refused === item.nonce && <p className={PROMPT_ERROR}>Could not submit. Try again.</p>}
                </>
              )}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
