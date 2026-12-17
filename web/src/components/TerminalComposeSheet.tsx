import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { useSwipeToClose } from "../hooks/useSwipeToClose";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import type { LivePasteResult } from "../lib/generated/liveWire";
import { BACKDROP, BUTTON_PRIMARY, INPUT, SHEET, SHEET_HANDLE } from "../lib/surfaces";
import {
  captureComposeDraftClear,
  discardComposeDraft,
  markComposeDraftOpened,
  readComposeDraft,
  setComposeDraft,
} from "../lib/terminalComposeDrafts";
import { toastBus } from "../lib/toastBus";
import { StrokeIcon } from "./icons";

const HEADER_BUTTON =
  "size-11 shrink-0 rounded-[10px] flex items-center justify-center text-text-secondary hover:bg-surface-700/50 hover:text-text-primary disabled:opacity-40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

const RECEIPT_FAILURE = {
  refused: "Not sent: the terminal refused the paste.",
  partial: "The terminal accepted some input but did not confirm submission. Check the pane before retrying.",
  unconfirmed: "The terminal did not confirm delivery. Check the pane before retrying.",
};

interface Props {
  readOnly: boolean;
  open?: boolean;
  /** The Session terminal's draft, from `composeDraftKey`. */
  draftKey: string;
  /** The Session's title, as its header shows it. */
  title: string;
  /** Soft keyboard height above the home-indicator inset, which the sheet adds since its parent drops it. */
  bottomInset: number;
  /** The Daemon's disposition, or a synchronous local refusal before sending. */
  onSubmit: (text: string) => false | Promise<LivePasteResult>;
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
  bottomInset,
  readOnly,
  open = true,
  onSubmit,
  notSentReason,
  canSend,
  onClose,
}: Props) {
  const textRef = useRef<HTMLTextAreaElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const [opened, setOpened] = useState(() => readComposeDraft(draftKey));
  const [wasOpen, setWasOpen] = useState(open);
  const [empty, setEmpty] = useState(!opened.text);
  // False once storage refuses the draft; it is then kept only until a reload.
  const [stored, setStored] = useState(opened.stored);
  if (wasOpen !== open) {
    setWasOpen(open);
    if (open) {
      const current = readComposeDraft(draftKey);
      setOpened(current);
      setEmpty(!current.text);
      setStored(current.stored);
    }
  }
  // The reason as it was at the refusal, kept until the text changes or Send becomes possible again.
  const [refused, setRefused] = useState<{ text: string; local: boolean } | null>(null);
  const pendingRef = useRef(false);
  const editRevision = useRef(0);
  const [pending, setPending] = useState(false);
  // Only the change to sendable clears it: canSend is a snapshot, and a Send refused while it still reads true
  // (a socket already closing) must keep its reason.
  const [wasSendable, setWasSendable] = useState(canSend);
  if (canSend !== wasSendable) {
    setWasSendable(canSend);
    if (canSend && refused?.local) setRefused(null);
  }

  const grow = useCallback(() => {
    const ta = textRef.current;
    if (!ta) return;
    ta.style.height = "auto";
    ta.style.height = `${ta.scrollHeight}px`;
  }, []);

  // The terminal controls behind the sheet stay mounted, so Tab wraps instead of leaving.
  useFocusTrap(() => dialogRef.current, { active: open });
  // Closing without Send's hardware chord drops the keyboard too; iOS can keep it up for an unmounted textarea.
  const dismiss = () => {
    textRef.current?.blur();
    onClose(false);
  };
  const swipe = useSwipeToClose(dialogRef, dismiss);

  useEffect(() => {
    // Synchronize the shared Undo toast with this sheet's mounted visibility.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (open) markComposeDraftOpened(draftKey);
  }, [open, draftKey]);

  // With the opener's flushSync this runs inside the tap, so iOS raises the keyboard.
  useLayoutEffect(() => {
    const ta = textRef.current;
    if (!ta) return;
    grow();
    ta.focus();
    ta.setSelectionRange(ta.value.length, ta.value.length);
  }, [grow, open]);

  const deliver = (keepTyping: boolean) => {
    const text = textRef.current?.value ?? "";
    if (readOnly || pendingRef.current || !text.trim()) return;
    const revision = editRevision.current;
    const clearDraft = captureComposeDraftClear(draftKey, text);
    const receipt = onSubmit(text);
    if (!receipt) {
      setRefused({ text: notSentReason, local: true });
      return;
    }
    pendingRef.current = true;
    setPending(true);
    void receipt.then((result) => {
      pendingRef.current = false;
      if (result === "delivered") clearDraft();
      setPending(false);
      if (result !== "delivered") {
        setRefused({ text: RECEIPT_FAILURE[result], local: false });
        return;
      }
      setRefused(null);
      if (editRevision.current !== revision || textRef.current?.value !== text) return;
      // A tapped Send drops the keyboard; the hardware chord keeps typing in the terminal.
      if (!keepTyping) textRef.current.blur();
      onClose(keepTyping);
    });
  };

  const discard = () => {
    discardComposeDraft(draftKey, textRef.current?.value ?? "", (undo) =>
      toastBus.handler?.infoAction("Draft discarded", "Undo", undo),
    );
    dismiss();
  };

  const onKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      e.preventDefault();
      dismiss();
    } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      deliver(true);
    }
  };

  if (!open) return null;
  return (
    <div
      className="absolute inset-x-0 top-0 z-30 flex flex-col justify-end"
      style={{ bottom: `calc(${bottomInset}px + env(safe-area-inset-bottom))` }}
    >
      <div className={`absolute inset-0 ${BACKDROP}`} onClick={dismiss} data-compose-backdrop />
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
            <button type="button" aria-label="Minimize. Your draft is kept" className={HEADER_BUTTON} onClick={dismiss}>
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
              disabled={empty}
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
        <textarea
          ref={textRef}
          aria-label="Message"
          defaultValue={opened.text}
          placeholder="Type, dictate, or long-press to paste"
          rows={2}
          onInput={(e) => {
            const value = e.currentTarget.value;
            setStored(setComposeDraft(draftKey, value));
            editRevision.current += 1;
            setEmpty(!value.trim());
            setRefused(null);
            grow();
          }}
          // 16px stops iOS from zooming the page on focus.
          style={{ fontSize: "16px" }}
          className={`${INPUT} max-h-[40vh] resize-none overflow-y-auto`}
        />
        {refused !== null && (
          <p role="alert" className="text-sm text-status-error">
            {refused.text}
          </p>
        )}
        {/* preventDefault keeps the keyboard up until the terminal input takes focus. */}
        <div className="flex items-center gap-2" onMouseDown={(e) => e.preventDefault()}>
          <span className="flex-1 min-w-0 text-meta text-text-secondary">
            {stored ? "Draft saved" : "Draft kept until you reload"} · dictate with the keyboard’s mic
          </span>
          <button
            type="button"
            disabled={readOnly || empty || pending}
            className={BUTTON_PRIMARY}
            onClick={() => deliver(false)}
          >
            {pending ? "Sending…" : "Send"}
          </button>
        </div>
      </div>
    </div>
  );
}
