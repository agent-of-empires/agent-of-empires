import { useCallback, useLayoutEffect, useRef, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { useLatestRef } from "../../hooks/useLatestRef";
import { useSwipeToClose } from "../../hooks/useSwipeToClose";
import type { ApprovalDecision, ElicitationResolution } from "../../lib/acpTypes";
import { OFFLINE_TITLE, useServerDown } from "../../lib/connectionState";
import { BACKDROP, BUTTON_GHOST, BUTTON_SECONDARY, SHEET, SHEET_HANDLE } from "../../lib/surfaces";
import { ApprovalCard } from "./ApprovalCard";
import { AskUserQuestionCard } from "./AskUserQuestionCard";
import type { NeedsYouItem } from "./needsYou";
import { useRequestState, type RequestPhase } from "./requestState";
import { UrlElicitationCard } from "./UrlElicitationCard";

interface Props {
  items: NeedsYouItem[];
  index: number;
  open: boolean;
  /** Counts the user's moves, so a late Keep planning can tell whether one came since its click. */
  moves: () => number;
  snapshotSeen: boolean;
  canDecide: boolean;
  onIndex: (index: number) => void;
  onFold: () => void;
  onShowInChat: (nonce: string) => void;
  /** After Keep planning declined its plan; `at` is `moves()` at its click. */
  onKeepPlanning: (at: number) => void;
  /** Takes focus when the sheet goes away while holding it. */
  onGone: () => void;
  resolveApproval: (nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>;
  resolveElicitation: (nonce: string, resolution: ElicitationResolution) => Promise<void>;
}

/**
 * The phone's sheet over the needs-you bar, showing one request's card. The card shares its request's state with the
 * transcript's card (`useRequestState`), so both show the same answer and one decision at a time.
 */
export function NeedsYouSheet(props: Props) {
  const { items, index, open, onIndex, onFold, onShowInChat } = props;
  const dialogRef = useRef<HTMLDivElement>(null);
  const current = items[index];
  useFocusTrap(() => dialogRef.current, { active: open });
  const swipe = useSwipeToClose(dialogRef, open ? onFold : undefined);

  // A swipe that folded the sheet leaves its offset behind, since the sheet stays mounted. Focus moves in on opening, and
  // after a step only if it left the sheet with the card it was on.
  useLayoutEffect(() => {
    const el = dialogRef.current;
    if (!open || !el) return;
    el.style.transform = "";
    el.style.transition = "";
    if (!el.contains(document.activeElement)) el.focus();
  }, [open, current?.nonce]);

  // Removing the sheet with focus inside would leave focus on the page. A button disabled while its answer is in flight
  // has already dropped focus to the body, so an open sheet hands off from there too.
  const onGone = useLatestRef(props.onGone);
  const openNow = useLatestRef(open);
  const handOff = useCallback(
    (el: HTMLElement | null) => {
      const at = document.activeElement;
      if (el?.contains(at) || (openNow.current && (!at || at === document.body))) onGone.current();
    },
    [onGone, openNow],
  );
  useLayoutEffect(() => {
    const el = dialogRef.current;
    return () => handOff(el);
  }, [handOff]);

  if (!current) return null;

  const onKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "Escape") return;
    e.preventDefault();
    onFold();
  };

  return (
    // Inert while folded, so a plan viewer left open inside holds neither Tab nor Escape.
    <div hidden={!open} inert={!open} className="fixed inset-0 z-40 flex flex-col justify-end">
      <div className={`absolute inset-0 ${BACKDROP}`} onClick={onFold} aria-hidden />
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal={open}
        data-needs-you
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
        <div key={current.nonce} className="flex min-h-0 flex-col gap-2 overflow-y-auto">
          {"approval" in current ? (
            <ApprovalCard
              approval={current.approval}
              canDecide={props.canDecide}
              onResolve={(decision, optionId) => props.resolveApproval(current.nonce, decision, optionId)}
            />
          ) : current.elicitation.mode === "url" ? (
            <fieldset className="contents" disabled={!props.canDecide}>
              <UrlElicitationCard
                elicitation={current.elicitation}
                stale={!props.snapshotSeen || !props.canDecide}
                onResolve={(resolution) => props.resolveElicitation(current.nonce, resolution)}
              />
            </fieldset>
          ) : (
            <AskUserQuestionCard
              elicitation={current.elicitation}
              canDecide={props.canDecide}
              onResolve={(resolution) => props.resolveElicitation(current.nonce, resolution)}
            />
          )}
          {current.kind === "plan" && (
            <KeepPlanning
              nonce={current.nonce}
              canDecide={props.canDecide}
              decline={() => props.resolveApproval(current.nonce, "Deny")}
              moves={props.moves}
              onDeclined={props.onKeepPlanning}
            />
          )}
        </div>
      </div>
    </div>
  );
}

/** Declines the plan through the same in-flight state as its card's buttons, so only one decision is ever sent. */
function KeepPlanning(props: {
  nonce: string;
  canDecide: boolean;
  decline: () => Promise<void>;
  moves: () => number;
  onDeclined: (at: number) => void;
}) {
  const [phase, setPhase] = useRequestState<RequestPhase>(props.nonce, "phase", () => "pending");
  const offline = useServerDown();
  const keepPlanning = async () => {
    const at = props.moves();
    setPhase("submitting");
    try {
      await props.decline();
    } catch {
      return setPhase("rolled-back");
    }
    props.onDeclined(at);
  };
  return (
    <button
      type="button"
      disabled={!props.canDecide || phase === "submitting" || offline}
      title={offline ? OFFLINE_TITLE : undefined}
      onClick={() => void keepPlanning()}
      className={BUTTON_SECONDARY}
    >
      Keep planning
    </button>
  );
}
