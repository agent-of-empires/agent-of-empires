import { useCallback, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { useDictation } from "../hooks/useDictation";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { useSwipeToClose } from "../hooks/useSwipeToClose";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import { BEFORE_GOING } from "../lib/phoneApp";
import type { RecoveryPasteOutcome } from "../lib/generated/liveWire";
import { PANE_BACKDROP, SHEET, SHEET_HANDLE } from "../lib/surfaces";
import {
  clearComposeDraftIfHeld,
  discardComposeDraft,
  readComposeDraft,
  setComposeDraft,
  setComposeDraftIfHeld,
} from "../lib/terminalComposeDrafts";
import { toastBus } from "../lib/toastBus";
import { SendButton } from "./SendButton";
import { DictationControls, DictationNotices } from "./Dictation";
import { MessageField } from "./MessageField";
import { MESSAGE_FRAME, messageFieldClass } from "./messageFieldClasses";
import { StrokeIcon } from "./icons";

const HEADER_BUTTON =
  "size-11 shrink-0 rounded-[10px] flex items-center justify-center text-text-secondary hover:bg-surface-700/50 hover:text-text-primary disabled:opacity-40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

interface Props {
  readOnly: boolean;
  /** The terminal waits for a password: no dictation, and one under way ends. */
  secretPrompt: boolean;
  /** False while its terminal is hidden but kept mounted: a dictation under way ends there too. */
  active?: boolean;
  /** The Session terminal's draft, from `composeDraftKey`. */
  draftKey: string;
  /** The Session's title, as its header shows it. */
  title: string;
  /** Explicit recovery composition starts empty and never loads or overwrites a saved draft. */
  freshDraft?: boolean;
  /** Soft keyboard height above the home-indicator inset, which the sheet adds since its parent drops it. */
  bottomInset: number;
  /** Ordinary Compose reports socket admission; recovery waits for the daemon's delivery result. */
  onSubmit: (text: string) => boolean | Promise<RecoveryPasteOutcome>;
  /** Shown in the sheet after a refused send, since the sheet covers the terminal's own notice. */
  notSentReason: string;
  /** Whether a Send would reach the pane now; once it would, a refusal shown earlier no longer holds. */
  canSend: boolean;
  onClose: (refocusTerminal: boolean) => void;
}

/**
 * A native textarea for writing a prompt with autocorrect, dictation, and long-press paste, delivered as one paste.
 * Return adds a line; Send, or Ctrl or Cmd+Enter, sends. Minimizing keeps the draft, a delivered Send clears it, and
 * the bin discards it with Undo. It is uncontrolled so a React re-render never rewrites text iOS dictation is still inserting.
 */
export function TerminalComposeSheet({
  draftKey,
  title,
  freshDraft = false,
  bottomInset,
  readOnly,
  secretPrompt,
  active = true,
  onSubmit,
  notSentReason,
  canSend,
  onClose,
}: Props) {
  const textRef = useRef<HTMLTextAreaElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const [opened] = useState(() => (freshDraft ? { text: "", stored: false } : readComposeDraft(draftKey)));
  const [empty, setEmpty] = useState(!opened.text);
  // False once storage refuses the draft; it is then kept only until a reload.
  const [stored, setStored] = useState(opened.stored);
  // The reason as it was at the refusal, kept until the text changes or Send becomes possible again.
  const [refused, setRefused] = useState<string | null>(null);
  const [delivery, setDelivery] = useState<"pending" | "unconfirmed" | null>(null);
  // Only the change to sendable clears it: canSend is a snapshot, and a Send refused while it still reads true
  // (a socket already closing) must keep its reason.
  const [wasSendable, setWasSendable] = useState(canSend);
  if (canSend !== wasSendable) {
    setWasSendable(canSend);
    if (canSend) setRefused(null);
  }

  const grow = useCallback(() => {
    const ta = textRef.current;
    if (!ta) return;
    ta.style.height = "auto";
    ta.style.height = `${ta.scrollHeight}px`;
  }, []);

  // The text the sheet last took. An edit dictation took back is still in the textarea, never in the draft.
  const shown = useRef(opened.text);
  const changed = (value: string, kept = !freshDraft && setComposeDraft(draftKey, value)) => {
    shown.current = value;
    setStored(kept);
    setEmpty(!value.trim());
    setRefused(null);
    grow();
  };
  const dictating = !readOnly && !secretPrompt && active && delivery === null;
  const dictation = useDictation(
    {
      read: () => {
        const ta = textRef.current;
        return { text: ta?.value ?? "", start: ta?.selectionStart ?? 0, end: ta?.selectionEnd ?? 0 };
      },
      write: (text, caret) => {
        const ta = textRef.current;
        if (!ta) return;
        ta.value = text;
        ta.setSelectionRange(caret, caret);
        // Dictation writes late: a newer draft another tab stored meanwhile stays stored.
        changed(text, !freshDraft && setComposeDraftIfHeld(draftKey, text, shown.current));
        ta.scrollTop = ta.scrollHeight;
      },
    },
    { hints: [title], enabled: dictating },
  );

  // A tapped notification ends the dictation as Stop does, and hears from here whether it may lead away. The first
  // answer counts.
  const leave = useRef<((may: boolean) => void) | null>(null);
  const hold = useEffectEvent((event: Event) => {
    if (!["listening", "finishing"].includes(dictation.current())) return;
    // Another tap takes the place of an earlier one.
    leave.current?.(false);
    (event as CustomEvent<Promise<boolean>[]>).detail.push(new Promise((answer) => (leave.current = answer)));
    dictation.stop();
  });
  useEffect(() => {
    const onGoing = (event: Event) => hold(event);
    window.addEventListener(BEFORE_GOING, onGoing);
    return () => window.removeEventListener(BEFORE_GOING, onGoing);
  }, []);
  const ended = useEffectEvent(() => {
    const { problem } = dictation;
    // It stays for Try again, which closing would take away.
    leave.current?.(active && !(problem?.retry && !problem.anew));
  });
  useEffect(() => {
    if (dictation.phase === "idle") ended();
  }, [dictation.phase]);

  // The terminal controls behind the sheet stay mounted, so Tab wraps instead of leaving.
  useFocusTrap(() => dialogRef.current);
  // Closing without Send's hardware chord drops the keyboard too; iOS can keep it up for an unmounted textarea.
  const dismiss = () => {
    if (delivery === "pending") return;
    textRef.current?.blur();
    onClose(false);
    leave.current?.(true);
  };
  const swipe = useSwipeToClose(dialogRef, delivery === "pending" ? undefined : dismiss);

  // With the opener's flushSync this runs inside the tap, so iOS raises the keyboard.
  useLayoutEffect(() => {
    const ta = textRef.current;
    if (!ta) return;
    grow();
    ta.focus();
    ta.setSelectionRange(ta.value.length, ta.value.length);
  }, [grow]);

  const deliver = (keepTyping: boolean) => {
    const text = textRef.current?.value ?? "";
    if (readOnly || delivery !== null || dictation.busy || !text.trim()) return;
    const complete = () => {
      dictation.sent(text);
      if (!freshDraft) clearComposeDraftIfHeld(draftKey, text);
      // A tapped Send drops the keyboard; the hardware chord keeps typing in the terminal.
      if (!keepTyping) textRef.current?.blur();
      onClose(keepTyping);
    };
    const refuse = (reason: string) => {
      setRefused(reason);
      leave.current?.(false);
    };
    const result = onSubmit(text);
    if (typeof result === "boolean") {
      if (result) complete();
      else refuse(notSentReason);
      return;
    }

    setRefused(null);
    setDelivery("pending");
    void result.then((outcome) => {
      if (!dialogRef.current) return;
      if (outcome === "confirmed") complete();
      else if (outcome === "refused") {
        setDelivery(null);
        refuse("Not sent: the terminal no longer allows this retry.");
      } else {
        setDelivery("unconfirmed");
        leave.current?.(false);
      }
    });
  };

  const discard = () => {
    if (!freshDraft)
      discardComposeDraft(draftKey, textRef.current?.value ?? "", (undo) =>
        toastBus.handler?.infoAction("Draft discarded", "Undo", undo),
      );
    dismiss();
  };

  const onKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      e.preventDefault();
      if (dictation.busy) dictation.cancel();
      else dismiss();
    } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      if (!e.repeat) deliver(true);
    }
  };

  return (
    <div
      className="absolute inset-x-0 top-0 z-30 flex flex-col justify-end"
      style={{ bottom: `calc(${bottomInset}px + env(safe-area-inset-bottom))` }}
    >
      <div className={`absolute inset-0 ${PANE_BACKDROP}`} onClick={dismiss} data-compose-backdrop />
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label={`Compose a message to ${title}`}
        onKeyDown={onKeyDown}
        className={`relative flex flex-col gap-2 px-3 pb-3 ${SHEET}`}
      >
        <div {...swipe} className="touch-none">
          <div className={SHEET_HANDLE} aria-hidden />
          {/* Focus stays until the click: a keyboard dropping mid-tap slides the sheet out from under the finger. */}
          <div className="flex items-center gap-2 pt-1" onMouseDown={(e) => e.preventDefault()}>
            <button
              type="button"
              aria-label={freshDraft ? "Close retry" : "Minimize. Your draft is kept"}
              className={HEADER_BUTTON}
              disabled={delivery === "pending"}
              onClick={dismiss}
            >
              <StrokeIcon size={20} strokeWidth="1.75" hidden>
                <polyline points="6 9 12 15 18 9" />
              </StrokeIcon>
            </button>
            <div className="flex-1 min-w-0 flex flex-col items-center leading-tight">
              <span className="text-sm font-semibold text-text-primary">Compose</span>
              <span className="max-w-full truncate text-meta text-text-secondary">to {title}</span>
            </div>
            <button
              type="button"
              aria-label="Discard draft"
              disabled={empty || delivery === "pending"}
              className={HEADER_BUTTON}
              onClick={discard}
            >
              <StrokeIcon size={18} strokeWidth="1.75" hidden>
                <path d="M3 6h18" />
                <path d="M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2" />
                <path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" />
              </StrokeIcon>
            </button>
          </div>
        </div>
        <div className={MESSAGE_FRAME}>
          <MessageField dictation={dictation} size="text-base">
            <textarea
              ref={textRef}
              aria-label="Message"
              defaultValue={opened.text}
              placeholder={dictation.busy ? "Listening…" : "Type, dictate, or long-press to paste"}
              rows={2}
              aria-readonly={dictation.busy || delivery !== null}
              readOnly={delivery !== null}
              onInput={(e) => {
                if (dictation.accepts(e.currentTarget.value)) changed(e.currentTarget.value);
              }}
              // text-base, 16px, stops iOS from zooming the page on focus.
              className={messageFieldClass(dictation.busy, "text-base", "max-h-[40vh] overflow-y-auto")}
            />
          </MessageField>
          {delivery === "unconfirmed" && (
            <p role="alert" className="px-4 text-sm text-status-error">
              Delivery not confirmed. This is a copy of your text. Check the terminal before trying again.
            </p>
          )}
          {refused !== null && (
            <p role="alert" className="px-4 text-sm text-status-error">
              {refused}
            </p>
          )}
          <div className="px-4 empty:hidden">
            <DictationNotices dictation={dictation} />
          </div>
          {/* preventDefault keeps the keyboard up until the terminal input takes focus. */}
          <div
            className="flex items-center gap-2 border-t border-surface-800/60 px-2 pb-2 pt-1.5"
            onMouseDown={(e) => e.preventDefault()}
          >
            {!dictation.busy && (
              <span role="status" className="flex-1 min-w-0 px-2 text-meta text-text-secondary">
                {delivery === "pending"
                  ? "Waiting for delivery confirmation…"
                  : delivery === "unconfirmed"
                    ? "Copy only; not resent"
                    : freshDraft
                      ? "New operation; draft not saved"
                      : stored
                        ? "Draft saved"
                        : "Draft kept until you reload"}
              </span>
            )}
            {dictating && <DictationControls dictation={dictation} onSend={() => deliver(false)} />}
            {!dictation.busy && (
              <SendButton
                disabled={readOnly || empty || delivery !== null}
                label="Send"
                title="Send, Ctrl or Cmd+Enter"
                onSend={() => deliver(false)}
              />
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
