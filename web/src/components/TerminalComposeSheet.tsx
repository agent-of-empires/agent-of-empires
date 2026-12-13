import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { useSwipeToClose } from "../hooks/useSwipeToClose";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import { BACKDROP, BUTTON_PRIMARY, INPUT, SHEET, SHEET_HANDLE } from "../lib/surfaces";
import {
  clearComposeDraftIfHeld,
  discardComposeDraft,
  markComposeDraftOpened,
  readComposeDraft,
  setComposeDraft,
} from "../lib/terminalComposeDrafts";
import { toastBus } from "../lib/toastBus";
import { applyShellCompletion, shellCompletions, type ShellCandidate } from "../lib/shellCompletion";
import { StrokeIcon } from "./icons";
import { useFilesIndex } from "./acp/useFilesIndex";

const KIND_LABEL: Record<ShellCandidate["kind"], string> = { command: "command", git: "git", path: "file" };

/** The draft and caret a list of choices was made for; a choice applies only while both still match. */
interface Choices {
  value: string;
  caret: number;
  start: number;
  candidates: ShellCandidate[];
}

const HEADER_BUTTON =
  "size-11 shrink-0 rounded-[10px] flex items-center justify-center text-text-secondary hover:bg-surface-700/50 hover:text-text-primary disabled:opacity-40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

interface Props {
  readOnly: boolean;
  /** The Session terminal's draft, from `composeDraftKey`. */
  draftKey: string;
  /** The Session's title, as its header shows it. */
  title: string;
  /** Soft keyboard height above the home-indicator inset, which the sheet adds since its parent drops it. */
  bottomInset: number;
  /** Whether the pane will receive the text. */
  onSubmit: (text: string) => boolean;
  /** Shown in the sheet after a refused send, since the sheet covers the terminal's own notice. */
  notSentReason: string;
  /** Whether a Send would reach the pane now; once it would, a refusal shown earlier no longer holds. */
  canSend: boolean;
  onClose: (refocusTerminal: boolean) => void;
  /** Workspace paths for a shell's Tab completion and Clear; absent leaves Tab to focus navigation. */
  completionFiles?: string[];
}

/** Compose for a paired shell, with local Tab completion over the Session's workspace files. */
export function ShellComposeSheet({ sessionId, ...props }: Omit<Props, "completionFiles"> & { sessionId: string }) {
  const { files } = useFilesIndex(sessionId);
  return <TerminalComposeSheet {...props} completionFiles={files} />;
}

/**
 * A native textarea for writing a prompt with autocorrect, dictation, and long-press paste, delivered as one paste.
 * Return adds a line; Send, or Ctrl or Cmd+Enter, sends. Minimizing keeps the draft, a delivered Send clears it, and
 * the bin discards it with Undo. A paired shell's Clear empties it in place. It is uncontrolled so a React re-render never rewrites text iOS dictation is still inserting.
 */
export function TerminalComposeSheet({
  draftKey,
  title,
  bottomInset,
  readOnly,
  onSubmit,
  notSentReason,
  canSend,
  onClose,
  completionFiles,
}: Props) {
  const textRef = useRef<HTMLTextAreaElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const [opened] = useState(() => readComposeDraft(draftKey));
  const [empty, setEmpty] = useState(!opened.text);
  // False once storage refuses the draft; it is then kept only until a reload.
  const [stored, setStored] = useState(opened.stored);
  // The reason as it was at the refusal, kept until the text changes or Send becomes possible again.
  const [refused, setRefused] = useState<string | null>(null);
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

  const [choices, setChoices] = useState<Choices | null>(null);
  const [activeChoice, setActiveChoice] = useState(0);
  const [noMatch, setNoMatch] = useState(false);
  const idBase = useId();
  const listId = `${idBase}-completions`;
  const scopeId = `${idBase}-scope`;

  const noteChange = (value: string) => {
    setStored(setComposeDraft(draftKey, value));
    setEmpty(!value.trim());
    setRefused(null);
    setChoices(null);
    setNoMatch(false);
    grow();
  };

  const insertChoice = (made: Choices, candidate: ShellCandidate) => {
    const ta = textRef.current;
    setChoices(null);
    // An edit or caret move since the list opened makes its offsets wrong, so the choice is dropped.
    if (!ta || ta.value !== made.value || ta.selectionStart !== made.caret || ta.selectionEnd !== made.caret) return;
    const next = applyShellCompletion(made.value, made.caret, made.start, candidate);
    ta.value = next.value;
    ta.focus();
    ta.setSelectionRange(next.caret, next.caret);
    noteChange(next.value);
  };

  /** Completes the word before the caret, or lists its choices; false when there is nothing to complete. */
  const complete = () => {
    const ta = textRef.current;
    if (!ta || !completionFiles || ta.selectionStart !== ta.selectionEnd) return false;
    const found = shellCompletions(ta.value, ta.selectionStart, completionFiles);
    if (!found) return false;
    const made = { value: ta.value, caret: ta.selectionStart, ...found };
    const only = found.candidates.length === 1 ? found.candidates[0] : undefined;
    if (only) insertChoice(made, only);
    else {
      setChoices(made);
      setActiveChoice(0);
    }
    return true;
  };

  /** Drops a list whose caret no longer matches the textarea's selection. */
  const dropIfCaretMoved = () => {
    const ta = textRef.current;
    if (!ta) return;
    const { selectionStart, selectionEnd } = ta;
    setChoices((c) => (c && (selectionStart !== c.caret || selectionEnd !== c.caret) ? null : c));
  };

  /** The Completion button's action, which a plain Tab also runs. */
  const runCompletion = () => {
    setNoMatch(!complete());
    textRef.current?.focus();
  };

  const onTextKeyDown = (e: ReactKeyboardEvent<HTMLTextAreaElement>) => {
    if (!completionFiles || e.nativeEvent.isComposing || e.keyCode === 229) return;
    const plain = !e.shiftKey && !e.altKey && !e.ctrlKey && !e.metaKey;
    if (choices) {
      const count = choices.candidates.length;
      // The sheet's handler closes the list on Escape, so let it through.
      if (e.key === "Escape") return;
      if (plain && (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Tab")) {
        e.preventDefault();
        const step = e.key === "ArrowUp" ? count - 1 : 1;
        setActiveChoice((i) => (i + step) % count);
      } else if (plain && e.key === "Enter") {
        e.preventDefault();
        const picked = choices.candidates[activeChoice];
        if (picked) insertChoice(choices, picked);
      }
      return;
    }
    // Plain Tab always completes, so focus stays put; Shift+Tab is left for keyboard navigation.
    if (plain && e.key === "Tab") {
      e.preventDefault();
      runCompletion();
    }
  };

  // The terminal controls behind the sheet stay mounted, so Tab wraps instead of leaving.
  useFocusTrap(() => dialogRef.current);
  // Closing without Send's hardware chord drops the keyboard too; iOS can keep it up for an unmounted textarea.
  const dismiss = () => {
    textRef.current?.blur();
    onClose(false);
  };
  const swipe = useSwipeToClose(dialogRef, dismiss);

  useEffect(() => markComposeDraftOpened(draftKey), [draftKey]);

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
    if (readOnly || !text.trim()) return;
    if (!onSubmit(text)) {
      setRefused(notSentReason);
      return;
    }
    clearComposeDraftIfHeld(draftKey, text);
    // A tapped Send drops the keyboard; the hardware chord keeps typing in the terminal.
    if (!keepTyping) textRef.current?.blur();
    onClose(keepTyping);
  };

  const discard = () => {
    discardComposeDraft(draftKey, textRef.current?.value ?? "", (undo) =>
      toastBus.handler?.infoAction("Draft discarded", "Undo", undo),
    );
    dismiss();
  };

  /** Empties the draft in place; a newer draft another tab saved stays in storage. */
  const clear = () => {
    const ta = textRef.current;
    if (!ta) return;
    clearComposeDraftIfHeld(draftKey, ta.value);
    ta.value = "";
    setStored(readComposeDraft(draftKey).stored);
    setEmpty(true);
    setRefused(null);
    setChoices(null);
    setNoMatch(false);
    grow();
    ta.focus();
  };

  const activeRef = useRef<HTMLLIElement>(null);
  useEffect(() => {
    activeRef.current?.scrollIntoView?.({ block: "nearest" });
  }, [activeChoice, choices]);

  const onKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    // An IME uses these keys to commit or cancel its own text.
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape" && choices) {
      // Wherever focus is in the sheet, the first Escape closes the list, not the sheet.
      e.preventDefault();
      e.stopPropagation();
      setChoices(null);
    } else if (e.key === "Escape") {
      e.preventDefault();
      dismiss();
    } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      deliver(true);
    }
  };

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
        className={`relative flex max-h-full min-h-0 flex-col gap-2 overflow-y-auto px-3 pb-3 ${SHEET}`}
      >
        <div {...swipe} className="touch-none shrink-0">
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
            {completionFiles && (
              <button
                type="button"
                disabled={empty}
                className="min-h-11 shrink-0 px-3 rounded-[10px] text-sm text-text-secondary hover:bg-surface-700/50 hover:text-text-primary disabled:opacity-40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
                onClick={clear}
              >
                Clear
              </button>
            )}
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
          onInput={(e) => noteChange(e.currentTarget.value)}
          onKeyDown={onTextKeyDown}
          onSelect={dropIfCaretMoved}
          onKeyUp={dropIfCaretMoved}
          onPointerUp={dropIfCaretMoved}
          aria-describedby={completionFiles ? scopeId : undefined}
          aria-controls={choices ? listId : undefined}
          aria-activedescendant={choices ? `${listId}-${activeChoice}` : undefined}
          // 16px stops iOS from zooming the page on focus.
          style={{ fontSize: "16px" }}
          className={`${INPUT} min-h-12 max-h-[40vh] shrink resize-none overflow-y-auto`}
        />
        {choices && (
          // Options take no focus: the textarea keeps the caret, and a tap's mousedown keeps the keyboard up.
          <ul
            id={listId}
            role="listbox"
            aria-label="Completions"
            className="flex max-h-36 min-h-11 shrink-0 flex-wrap gap-1 overflow-y-auto overscroll-contain"
            onMouseDown={(e) => e.preventDefault()}
          >
            {choices.candidates.map((candidate, i) => (
              <li
                key={candidate.insert}
                ref={i === activeChoice ? activeRef : undefined}
                id={`${listId}-${i}`}
                role="option"
                aria-selected={i === activeChoice}
                onClick={() => insertChoice(choices, candidate)}
                className={`min-h-11 max-w-full min-w-0 px-3 flex items-center gap-2 rounded-[10px] cursor-pointer font-mono text-sm break-all ${
                  i === activeChoice
                    ? "bg-surface-700 text-text-primary"
                    : "bg-surface-800 text-text-secondary hover:bg-surface-700/60"
                }`}
              >
                {candidate.insert}
                <span className="shrink-0 text-meta text-text-dim font-sans">{KIND_LABEL[candidate.kind]}</span>
              </li>
            ))}
          </ul>
        )}
        {completionFiles && (
          <p id={scopeId} className="shrink-0 text-meta text-text-secondary">
            {noMatch ? "No suggestions. " : ""}Tab completes commands, git and files. Shift+Tab moves focus. Nothing
            runs until Send.
          </p>
        )}
        {refused !== null && (
          <p role="alert" className="text-sm text-status-error">
            {refused}
          </p>
        )}
        {/* preventDefault keeps the keyboard up until the terminal input takes focus. */}
        <div className="flex shrink-0 items-center gap-2" onMouseDown={(e) => e.preventDefault()}>
          <span className="flex-1 min-w-0 text-meta text-text-secondary">
            {stored ? "Draft saved" : "Draft kept until you reload"}
            {completionFiles ? "" : " · dictate with the keyboard’s mic"}
          </span>
          {completionFiles && (
            <button
              type="button"
              className="min-h-11 shrink-0 px-3 rounded-[10px] border border-surface-700 text-sm text-text-primary hover:bg-surface-700/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
              onClick={runCompletion}
            >
              Completion
            </button>
          )}
          <button type="button" disabled={readOnly || empty} className={BUTTON_PRIMARY} onClick={() => deliver(false)}>
            Send
          </button>
        </div>
      </div>
    </div>
  );
}
